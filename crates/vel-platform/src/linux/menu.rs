//! Self-drawn Linux menu bar (toggled with Alt / F10) and context/dropdown popup
//! menus, sharing `menu_view` layout/navigation and `menu_skin` palette/metrics.
//!
//! Each open bar or popup owns a borderless `winit` popup window rendered into a
//! `softbuffer` surface with swash-shaped system UI text, avoiding any collision
//! with `vel-render`'s Vulkan swapchain on the main editor window.
use crate::{
    AppHandler, Appearance, MenuEntry,
    fonts::{FontData, FontFallback, FontFiles, SystemFontFallback, map_font_file},
    menu_skin::{self, MenuPalette, PopupStyle, Rgb},
    menu_view::{self, Hit, Kind, Level, Metrics, Nav, Panel, Point, Rect, Row, State},
    requests::MenuCommand,
};
use std::{collections::HashMap, num::NonZeroU32, sync::Arc};
use swash::{
    CacheKey, FontDataRef, FontRef, StringId,
    scale::{Render, ScaleContext, Source, image::Content},
    shape::ShapeContext,
    text::Codepoint,
};
use winit::{
    dpi::{PhysicalPosition, PhysicalSize},
    event::{ElementState, MouseButton, MouseScrollDelta},
    event_loop::ActiveEventLoop,
    keyboard::{Key, KeyCode, ModifiersState, NamedKey, PhysicalKey},
    platform::{
        wayland::ActiveEventLoopExtWayland,
        x11::{WindowAttributesExtX11, WindowType},
    },
    window::{Window, WindowId, WindowLevel},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Action {
    Named(MenuCommand),
    Minimize,
    Zoom,
    BringAll,
    Quit,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Item {
    pub(super) text: String,
    pub(super) shortcut: String,
    pub(super) mnemonic: Option<char>,
    pub(super) kind: Kind,
    pub(super) enabled: bool,
    pub(super) checked: bool,
    pub(super) action: Option<Action>,
    pub(super) children: Vec<Item>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Tree {
    pub(super) rows: Vec<Row>,
    pub(super) actions: Vec<Option<Action>>,
    pub(super) submenus: Vec<Option<Box<Tree>>>,
}

impl Tree {
    pub(super) fn from_items(items: &[Item]) -> Self {
        let mut rows = Vec::with_capacity(items.len());
        let mut actions = Vec::with_capacity(items.len());
        let mut submenus = Vec::with_capacity(items.len());
        for item in items {
            let sub = (item.kind == Kind::Submenu && !item.children.is_empty())
                .then(|| Box::new(Self::from_items(&item.children)));
            let child_rows = sub.as_ref().map_or_else(Vec::new, |t| t.rows.clone());
            rows.push(Row {
                text: item.text.clone(),
                shortcut: item.shortcut.clone(),
                mnemonic: item.mnemonic,
                kind: item.kind,
                enabled: item.enabled,
                checked: item.checked,
                children: child_rows,
            });
            actions.push(item.action.clone());
            submenus.push(sub);
        }
        Self {
            rows,
            actions,
            submenus,
        }
    }
}

pub(super) fn accelerator(chord: &str) -> String {
    let (modifiers, key) = chord.rsplit_once('+').unwrap_or(("", chord));
    let mut shown = Vec::new();
    for modifier in modifiers.split('+') {
        let label = match modifier {
            "super" | "command" | "cmd" | "control" | "ctrl" | "primary" => "Ctrl",
            "alt" | "option" => "Alt",
            "shift" => "Shift",
            "" => continue,
            _ => modifier,
        };
        if !shown.contains(&label) {
            shown.push(label);
        }
    }
    let key = match key {
        "enter" => "Enter".into(),
        "escape" => "Esc".into(),
        "backspace" => "Backspace".into(),
        "space" => "Space".into(),
        "tab" => "Tab".into(),
        "delete" => "Del".into(),
        "home" => "Home".into(),
        "end" => "End".into(),
        "left" => "Left".into(),
        "right" => "Right".into(),
        "up" => "Up".into(),
        "down" => "Down".into(),
        "pageup" => "PgUp".into(),
        "pagedown" => "PgDn".into(),
        "" => "+".into(),
        _ => key.to_uppercase(),
    };
    shown.push(&key);
    shown.join("+")
}

pub(super) fn key_hint(hint: &str) -> String {
    hint.split(", ")
        .map(|chord| chord.replace("Super+", "Ctrl+").replace("Cmd+", "Ctrl+"))
        .collect::<Vec<_>>()
        .join(", ")
}

pub(super) fn model(app: &dyn AppHandler, entries: &[MenuEntry]) -> Vec<Item> {
    let mut result = Vec::<Item>::new();
    for entry in entries {
        if entry.caption == "-" {
            if result
                .last()
                .is_some_and(|item| item.kind != Kind::Separator)
            {
                result.push(Item {
                    text: "-".into(),
                    shortcut: String::new(),
                    mnemonic: None,
                    kind: Kind::Separator,
                    enabled: false,
                    checked: false,
                    action: None,
                    children: Vec::new(),
                });
            }
            continue;
        }
        let caption = app.menu_caption(&entry.id).unwrap_or(&entry.caption);
        let action = match entry.command.as_deref() {
            Some("native_minimize") => Some(Action::Minimize),
            Some("native_zoom") => Some(Action::Zoom),
            Some("native_bring_all_to_front") => Some(Action::BringAll),
            Some("native_quit") => Some(Action::Quit),
            Some("native_services" | "native_hide" | "native_hide_others" | "native_show_all") => {
                continue;
            }
            Some(name) if app.command_visible(name, &entry.args) => {
                Some(Action::Named(MenuCommand {
                    name: name.into(),
                    args: entry.args.clone(),
                }))
            }
            Some(_) => continue,
            None => None,
        };
        let children = model(app, &entry.children);
        if children.is_empty() && action.is_none() {
            continue;
        }
        let (enabled, checked) = match &action {
            Some(Action::Named(command)) => (
                app.command_enabled(&command.name, &command.args),
                app.command_checked(&command.name, &command.args),
            ),
            _ => (true, false),
        };
        result.push(Item {
            text: caption.replace(['\t', '\n', '\r'], " "),
            shortcut: entry
                .shortcut
                .as_deref()
                .map(accelerator)
                .or_else(|| entry.shortcut_hint.as_deref().map(key_hint))
                .unwrap_or_default(),
            mnemonic: entry.mnemonic.filter(char::is_ascii_alphanumeric),
            kind: if children.is_empty() {
                Kind::Item
            } else {
                Kind::Submenu
            },
            enabled,
            checked,
            action,
            children,
        });
    }
    if result
        .last()
        .is_some_and(|item| item.kind == Kind::Separator)
    {
        result.pop();
    }
    result
}

#[derive(Clone, Debug)]
pub(super) struct BarEntry {
    pub(super) title: String,
    pub(super) mnemonic: Option<char>,
    pub(super) children: Vec<MenuEntry>,
}

pub(super) fn build_bar_entries(entries: &[MenuEntry]) -> Vec<BarEntry> {
    let mut taken: Vec<char> = entries
        .iter()
        .filter_map(|e| e.mnemonic.map(|c| c.to_ascii_lowercase()))
        .collect();
    let mut bar = Vec::new();
    for entry in entries {
        if entry.children.is_empty() {
            continue;
        }
        let mnemonic = entry
            .mnemonic
            .filter(char::is_ascii_alphanumeric)
            .or_else(|| {
                let letter = entry.caption.chars().find(|ch| {
                    ch.is_ascii_alphabetic() && !taken.contains(&ch.to_ascii_lowercase())
                })?;
                taken.push(letter.to_ascii_lowercase());
                Some(letter)
            });
        bar.push(BarEntry {
            title: entry.caption.replace(['\t', '\n', '\r'], " "),
            mnemonic,
            children: entry.children.clone(),
        });
    }
    bar
}

struct LoadedFace {
    data: Arc<FontData>,
    offset: u32,
    key: CacheKey,
    name: String,
}

impl LoadedFace {
    fn font_ref(&self) -> FontRef<'_> {
        FontRef {
            data: &self.data,
            offset: self.offset,
            key: self.key,
        }
    }
}

pub(super) struct MenuPainter {
    faces: Vec<LoadedFace>,
    files: FontFiles,
    fallback_cache: HashMap<char, usize>,
    shaper: ShapeContext,
    scaler: ScaleContext,
}

impl Default for MenuPainter {
    fn default() -> Self {
        Self::new()
    }
}

impl MenuPainter {
    pub(super) fn new() -> Self {
        let mut files = FontFiles::new();
        let mut faces = Vec::new();
        if let Some(desc) =
            crate::fonts::font_named("system-ui").or_else(|| crate::fonts::font_named("monospace"))
            && let Some(loaded) = Self::load_face(&desc.path, &desc.postscript_name, &mut files)
        {
            faces.push(loaded);
        }
        Self {
            faces,
            files,
            fallback_cache: HashMap::new(),
            shaper: ShapeContext::new(),
            scaler: ScaleContext::new(),
        }
    }

    fn load_face(path: &std::path::Path, name: &str, files: &mut FontFiles) -> Option<LoadedFace> {
        let data = map_font_file(path, files).ok()?;
        let collection = FontDataRef::new(&data)?;
        let font = collection
            .fonts()
            .find(|f| {
                f.localized_strings().any(|s| {
                    matches!(
                        s.id(),
                        StringId::PostScript | StringId::Full | StringId::Family
                    ) && s.to_string() == name
                })
            })
            .or_else(|| collection.fonts().next())?;
        Some(LoadedFace {
            offset: font.offset,
            key: font.key,
            name: name.to_owned(),
            data,
        })
    }

    fn face_for_char(&mut self, ch: char) -> usize {
        if self.faces.is_empty() {
            return 0;
        }
        if self.faces[0].font_ref().charmap().map(ch) != 0 {
            return 0;
        }
        if let Some(&idx) = self.fallback_cache.get(&ch) {
            return idx;
        }
        if let Some((idx, _)) = self
            .faces
            .iter()
            .enumerate()
            .skip(1)
            .find(|(_, f)| f.font_ref().charmap().map(ch) != 0)
        {
            self.fallback_cache.insert(ch, idx);
            return idx;
        }
        let primary_name = self.faces[0].name.clone();
        let resolved = SystemFontFallback
            .resolve(&primary_name, ch)
            .and_then(|d| Self::load_face(&d.path, &d.postscript_name, &mut self.files))
            .map(|loaded| {
                let idx = self.faces.len();
                self.faces.push(loaded);
                idx
            })
            .unwrap_or(0);
        if self.fallback_cache.len() < 2048 {
            self.fallback_cache.insert(ch, resolved);
        }
        resolved
    }

    fn font_px(dpi: u32) -> f32 {
        (13. * dpi.max(48) as f32 / 96.).round().max(11.)
    }

    pub(super) fn line_metrics(&self, dpi: u32) -> (i32, i32) {
        let px = Self::font_px(dpi);
        if let Some(primary) = self.faces.first() {
            let m = primary.font_ref().metrics(&[]).scale(px);
            let ascent = m.ascent.ceil().max(10.) as i32;
            let height = (m.ascent + m.descent.abs()).ceil().max(14.) as i32;
            (ascent, height)
        } else {
            let h = menu_skin::px(16, dpi);
            (menu_skin::px(12, dpi), h)
        }
    }

    pub(super) fn measure_text(&mut self, text: &str, dpi: u32) -> (i32, i32) {
        let (_, height) = self.line_metrics(dpi);
        if text.is_empty() {
            return (0, height);
        }
        if self.faces.is_empty() {
            return (text.chars().count() as i32 * menu_skin::px(8, dpi), height);
        }
        let px = Self::font_px(dpi);
        let mut runs: Vec<(usize, usize, usize)> = Vec::new();
        for (byte_idx, ch) in text.char_indices() {
            let face = self.face_for_char(ch);
            let end = byte_idx + ch.len_utf8();
            if let Some(last) = runs.last_mut()
                && last.2 == face
            {
                last.1 = end;
            } else {
                runs.push((byte_idx, end, face));
            }
        }
        let mut advance = 0.0f32;
        for (start, end, face_idx) in runs {
            let slice = &text[start..end];
            let font = self.faces[face_idx].font_ref();
            let mut builder = self.shaper.builder(font).size(px);
            if let Some(c) = slice.chars().find(|c| !c.is_whitespace()) {
                builder = builder.script(c.script());
            }
            let mut shaper = builder.build();
            shaper.add_str(slice);
            shaper.shape_with(|cluster| advance += cluster.advance());
        }
        (advance.ceil().max(0.) as i32, height)
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_text(
        &mut self,
        canvas: &mut Canvas,
        text: &str,
        x: i32,
        top: i32,
        box_height: i32,
        dpi: u32,
        color: Rgb,
        mnemonic: Option<char>,
        show_mnemonic: bool,
    ) {
        if text.is_empty() || self.faces.is_empty() {
            return;
        }
        let px = Self::font_px(dpi);
        let (ascent, text_h) = self.line_metrics(dpi);
        let baseline = top + (box_height - text_h) / 2 + ascent;

        let mnemonic_span = if show_mnemonic {
            mnemonic.and_then(|m| {
                text.char_indices()
                    .find(|(_, c)| c.eq_ignore_ascii_case(&m))
                    .map(|(start, c)| (start, start + c.len_utf8()))
            })
        } else {
            None
        };

        let mut runs: Vec<(usize, usize, usize)> = Vec::new();
        for (byte_idx, ch) in text.char_indices() {
            let face = self.face_for_char(ch);
            let end = byte_idx + ch.len_utf8();
            if let Some(last) = runs.last_mut()
                && last.2 == face
            {
                last.1 = end;
            } else {
                runs.push((byte_idx, end, face));
            }
        }

        let mut pen_x = x as f32;
        let mut underline_x: Option<(i32, i32)> = None;
        for (start, end, face_idx) in runs {
            let slice = &text[start..end];
            let font = self.faces[face_idx].font_ref();
            let mut glyphs = Vec::new();
            {
                let mut builder = self.shaper.builder(font).size(px);
                if let Some(c) = slice.chars().find(|c| !c.is_whitespace()) {
                    builder = builder.script(c.script());
                }
                let mut shaper = builder.build();
                shaper.add_str(slice);
                shaper.shape_with(|cluster| {
                    let abs_start = start + cluster.source.start as usize;
                    let abs_end = start + cluster.source.end as usize;
                    let cluster_adv = cluster.advance();
                    if let Some((ms, me)) = mnemonic_span
                        && abs_start <= ms
                        && me <= abs_end
                    {
                        underline_x = Some((
                            pen_x.round() as i32,
                            (pen_x + cluster_adv).round().max(pen_x.round() + 1.) as i32,
                        ));
                    }
                    for g in cluster.glyphs {
                        glyphs.push((g.id, pen_x + g.x, g.y));
                        pen_x += g.advance;
                    }
                });
            }
            let mut scaler = self.scaler.builder(font).size(px).hint(true).build();
            for (id, gx, gy) in glyphs {
                if let Some(img) = Render::new(&[Source::Outline]).render(&mut scaler, id)
                    && img.content == Content::Mask
                {
                    let left = gx.round() as i32 + img.placement.left;
                    let y0 = baseline - gy.round() as i32 - img.placement.top;
                    canvas.blend_mask(
                        left,
                        y0,
                        img.placement.width as i32,
                        img.placement.height as i32,
                        &img.data,
                        color,
                    );
                }
            }
        }

        if let Some((ux0, ux1)) = underline_x {
            let thickness = menu_skin::px(1, dpi).max(1);
            let uy = baseline + menu_skin::px(2, dpi).max(1);
            canvas.fill_rect(ux0, uy, ux1 - ux0, thickness, color);
        }
    }
}

struct Canvas {
    width: i32,
    height: i32,
    pixels: Vec<u32>,
}

impl Canvas {
    fn new(width: i32, height: i32, fill: Rgb) -> Self {
        let w = width.max(1);
        let h = height.max(1);
        Self {
            width: w,
            height: h,
            pixels: vec![pack_rgb(fill); (w as usize) * (h as usize)],
        }
    }

    fn fill_rect(&mut self, x: i32, y: i32, w: i32, h: i32, color: Rgb) {
        let x0 = x.clamp(0, self.width);
        let y0 = y.clamp(0, self.height);
        let x1 = (x + w).clamp(0, self.width);
        let y1 = (y + h).clamp(0, self.height);
        let packed = pack_rgb(color);
        for row in y0..y1 {
            let start = (row * self.width + x0) as usize;
            let end = (row * self.width + x1) as usize;
            self.pixels[start..end].fill(packed);
        }
    }

    fn stroke_border(&mut self, x: i32, y: i32, w: i32, h: i32, thickness: i32, color: Rgb) {
        let t = thickness.max(1);
        self.fill_rect(x, y, w, t, color);
        self.fill_rect(x, y + h - t, w, t, color);
        self.fill_rect(x, y + t, t, (h - 2 * t).max(0), color);
        self.fill_rect(x + w - t, y + t, t, (h - 2 * t).max(0), color);
    }

    fn fill_rounded(&mut self, x: i32, y: i32, w: i32, h: i32, radius: i32, color: Rgb) {
        let r = menu_skin::clamp_radius(w, h, radius);
        if r <= 0 {
            self.fill_rect(x, y, w, h, color);
            return;
        }
        let x0 = x.clamp(0, self.width);
        let y0 = y.clamp(0, self.height);
        let x1 = (x + w).clamp(0, self.width);
        let y1 = (y + h).clamp(0, self.height);
        let rf = r as f32;
        for py in y0..y1 {
            for px in x0..x1 {
                let lx = px - x;
                let ly = py - y;
                let cx = if lx < r {
                    r - 1 - lx
                } else if lx >= w - r {
                    lx - (w - r)
                } else {
                    0
                };
                let cy = if ly < r {
                    r - 1 - ly
                } else if ly >= h - r {
                    ly - (h - r)
                } else {
                    0
                };
                if cx == 0 && cy == 0 {
                    self.pixels[(py * self.width + px) as usize] = pack_rgb(color);
                } else {
                    let dist = ((cx as f32 + 0.5).hypot(cy as f32 + 0.5)) - rf;
                    let coverage = (0.5 - dist).clamp(0., 1.);
                    if coverage > 0. {
                        self.blend_pixel(px, py, color, (coverage * 255.).round() as u8);
                    }
                }
            }
        }
    }

    fn blend_pixel(&mut self, x: i32, y: i32, color: Rgb, alpha: u8) {
        if x < 0 || y < 0 || x >= self.width || y >= self.height || alpha == 0 {
            return;
        }
        let idx = (y * self.width + x) as usize;
        if alpha == 255 {
            self.pixels[idx] = pack_rgb(color);
            return;
        }
        let dst = unpack_rgb(self.pixels[idx]);
        let a = u32::from(alpha);
        let inv = 255 - a;
        let out = [
            ((u32::from(color[0]) * a + u32::from(dst[0]) * inv + 127) / 255) as u8,
            ((u32::from(color[1]) * a + u32::from(dst[1]) * inv + 127) / 255) as u8,
            ((u32::from(color[2]) * a + u32::from(dst[2]) * inv + 127) / 255) as u8,
        ];
        self.pixels[idx] = pack_rgb(out);
    }

    fn blend_mask(&mut self, x: i32, y: i32, w: i32, h: i32, mask: &[u8], color: Rgb) {
        for row in 0..h {
            let py = y + row;
            if py < 0 || py >= self.height {
                continue;
            }
            for col in 0..w {
                let px = x + col;
                if px < 0 || px >= self.width {
                    continue;
                }
                let a = mask[(row * w + col) as usize];
                if a != 0 {
                    self.blend_pixel(px, py, color, a);
                }
            }
        }
    }

    fn draw_checkmark(&mut self, cx: i32, cy: i32, dpi: u32, color: Rgb) {
        let arm_left = menu_skin::px(3, dpi).max(2);
        let arm_right = menu_skin::px(6, dpi).max(4);
        let stroke = menu_skin::px(2, dpi).max(1);
        for step in 0..=arm_left {
            self.fill_rect(cx - arm_left + step, cy + step - 1, stroke, stroke, color);
        }
        for step in 0..=arm_right {
            self.fill_rect(cx + step, cy + arm_left - 1 - step, stroke, stroke, color);
        }
    }

    fn draw_chevron(&mut self, cx: i32, cy: i32, dpi: u32, color: Rgb) {
        let half = menu_skin::px(4, dpi).max(3);
        let stroke = menu_skin::px(2, dpi).max(1);
        for step in 0..=half {
            self.fill_rect(
                cx - half / 2 + step,
                cy - half + step,
                stroke,
                stroke,
                color,
            );
            self.fill_rect(
                cx - half / 2 + step,
                cy + half - step,
                stroke,
                stroke,
                color,
            );
        }
    }
}

fn pack_rgb([r, g, b]: Rgb) -> u32 {
    0xff00_0000 | (u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b)
}

fn unpack_rgb(pixel: u32) -> Rgb {
    [
        ((pixel >> 16) & 0xff) as u8,
        ((pixel >> 8) & 0xff) as u8,
        (pixel & 0xff) as u8,
    ]
}

struct PopupSurface {
    window: Arc<Window>,
    surface: softbuffer::Surface<Arc<Window>, Arc<Window>>,
}

impl PopupSurface {
    fn create(
        event_loop: &ActiveEventLoop,
        title: &str,
        rect: Rect,
        dropdown: bool,
    ) -> Option<Self> {
        let width = rect.width().max(1) as u32;
        let height = rect.height().max(1) as u32;
        let mut attrs = Window::default_attributes()
            .with_title(title)
            .with_decorations(false)
            .with_resizable(false)
            .with_inner_size(PhysicalSize::new(width, height))
            .with_position(PhysicalPosition::new(rect.left, rect.top))
            .with_window_level(WindowLevel::AlwaysOnTop);
        if !event_loop.is_wayland() {
            attrs = attrs
                .with_override_redirect(true)
                .with_x11_window_type(vec![if dropdown {
                    WindowType::DropdownMenu
                } else {
                    WindowType::PopupMenu
                }]);
        }
        let window = Arc::new(event_loop.create_window(attrs).ok()?);
        let context = softbuffer::Context::new(Arc::clone(&window)).ok()?;
        let surface = softbuffer::Surface::new(&context, Arc::clone(&window)).ok()?;
        Some(Self { window, surface })
    }

    fn present(&mut self, canvas: &Canvas) {
        let Some(w) = NonZeroU32::new(canvas.width.max(1) as u32) else {
            return;
        };
        let Some(h) = NonZeroU32::new(canvas.height.max(1) as u32) else {
            return;
        };
        if self.surface.resize(w, h).is_err() {
            return;
        }
        if let Ok(mut buffer) = self.surface.buffer_mut() {
            let len = buffer.len().min(canvas.pixels.len());
            buffer[..len].copy_from_slice(&canvas.pixels[..len]);
            let _ = buffer.present();
        }
    }
}

struct BarWindow {
    popup: PopupSurface,
    rect: Rect,
    item_rects: Vec<Rect>,
    hot: Option<usize>,
    show_mnemonics: bool,
}

struct PopupPanel {
    popup: PopupSurface,
    tree: Tree,
    metrics: Metrics,
    panel: Panel,
    rect: Rect,
    state: State,
    show_mnemonics: bool,
}

/// Active menu bar and/or popup chain for one editor window.
pub(super) struct MenuSession {
    dpi: u32,
    palette: MenuPalette,
    style: PopupStyle,
    work_area: Rect,
    bar_entries: Vec<BarEntry>,
    bar: Option<BarWindow>,
    popups: Vec<PopupPanel>,
    cursor: HashMap<WindowId, (i32, i32)>,
}

pub(super) enum MenuResponse {
    None,
    Closed,
    Run(Action),
}

impl MenuSession {
    pub(super) fn menu_palette_for(
        appearance: Appearance,
        title_theme: (Option<Appearance>, Option<[f32; 4]>, Option<[f32; 4]>),
    ) -> MenuPalette {
        let dark = title_theme.0.unwrap_or(appearance) == Appearance::Dark;
        let accent = title_theme
            .2
            .or_else(super::shell::accent_color)
            .map(|c| [c[0], c[1], c[2]].map(|v| (v.clamp(0., 1.) * 255.).round() as u8));
        menu_skin::menu_palette(dark, title_theme.1, accent)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn open_bar(
        event_loop: &ActiveEventLoop,
        painter: &mut MenuPainter,
        entries: &[MenuEntry],
        app: &dyn AppHandler,
        parent_origin: Point,
        parent_width: i32,
        work_area: Rect,
        dpi: u32,
        palette: MenuPalette,
        initial_dropdown: Option<usize>,
        initial_hot: usize,
    ) -> Option<Self> {
        let bar_entries = build_bar_entries(entries);
        if bar_entries.is_empty() {
            return None;
        }
        let (_, text_h) = painter.line_metrics(dpi);
        let bar_height = menu_skin::bar_item_size((0, text_h), 0, dpi).1 + menu_skin::px(6, dpi);
        let mut x = 0;
        let mut item_rects = Vec::with_capacity(bar_entries.len());
        for item in &bar_entries {
            let (tw, th) = painter.measure_text(&item.title, dpi);
            let (iw, _) = menu_skin::bar_item_size((tw, th), bar_height, dpi);
            item_rects.push(Rect {
                left: x,
                top: 0,
                right: x + iw,
                bottom: bar_height,
            });
            x += iw;
        }
        let total_width = parent_width.max(x).max(menu_skin::px(160, dpi));
        let rect = Rect {
            left: parent_origin.x,
            top: parent_origin.y,
            right: parent_origin.x + total_width,
            bottom: parent_origin.y + bar_height,
        };
        let popup = PopupSurface::create(event_loop, "Velocity Menu Bar", rect, true)?;
        let hot = Some(
            initial_dropdown
                .unwrap_or(initial_hot)
                .min(bar_entries.len() - 1),
        );
        let style = PopupStyle::new(palette, dpi);
        let mut session = Self {
            dpi,
            palette,
            style,
            work_area,
            bar_entries,
            bar: Some(BarWindow {
                popup,
                rect,
                item_rects,
                hot,
                show_mnemonics: true,
            }),
            popups: Vec::new(),
            cursor: HashMap::new(),
        };
        session.paint_bar(painter);
        if let Some(idx) = initial_dropdown {
            let _ = session.open_bar_dropdown(event_loop, painter, app, idx, true);
        }
        Some(session)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn open_context(
        event_loop: &ActiveEventLoop,
        painter: &mut MenuPainter,
        entries: &[MenuEntry],
        app: &dyn AppHandler,
        at_screen: Point,
        work_area: Rect,
        dpi: u32,
        palette: MenuPalette,
    ) -> Option<Self> {
        let items = model(app, entries);
        if items.is_empty() {
            return None;
        }
        let tree = Tree::from_items(&items);
        let style = PopupStyle::new(palette, dpi);
        let mut session = Self {
            dpi,
            palette,
            style,
            work_area,
            bar_entries: Vec::new(),
            bar: None,
            popups: Vec::new(),
            cursor: HashMap::new(),
        };
        let anchor = Rect {
            left: at_screen.x,
            top: at_screen.y,
            right: at_screen.x,
            bottom: at_screen.y,
        };
        session.push_popup(
            event_loop,
            painter,
            tree,
            anchor,
            Level::Context,
            None,
            false,
        )?;
        Some(session)
    }

    pub(super) fn owns_window(&self, id: WindowId) -> bool {
        self.bar.as_ref().is_some_and(|b| b.popup.window.id() == id)
            || self.popups.iter().any(|p| p.popup.window.id() == id)
    }

    pub(super) fn bar_last_index(&self) -> Option<usize> {
        self.bar.as_ref().and_then(|b| b.hot)
    }

    fn measure_tree(&self, painter: &mut MenuPainter, rows: &[Row]) -> Metrics {
        let (_, text_h) = painter.line_metrics(self.dpi);
        let mut max_width = menu_skin::px(140, self.dpi);
        for row in rows {
            if row.kind == Kind::Separator {
                continue;
            }
            let (tw, th) = painter.measure_text(&row.text, self.dpi);
            let sw = if row.shortcut.is_empty() {
                0
            } else {
                painter.measure_text(&row.shortcut, self.dpi).0
            };
            let (w, _) = menu_skin::popup_item_size((tw, th), sw, self.dpi);
            max_width = max_width.max(w);
        }
        Metrics::new(text_h, max_width, self.dpi)
    }

    #[allow(clippy::too_many_arguments)]
    fn push_popup(
        &mut self,
        event_loop: &ActiveEventLoop,
        painter: &mut MenuPainter,
        tree: Tree,
        anchor_or_row: Rect,
        level: Level,
        parent_rect: Option<Rect>,
        keyboard_opened: bool,
    ) -> Option<()> {
        if tree.rows.is_empty() {
            return None;
        }
        let metrics = self.measure_tree(painter, &tree.rows);
        let avail = (self.work_area.height() - 2 * menu_skin::px(8, self.dpi)).max(metrics.row);
        let panel = menu_view::layout(&tree.rows, metrics, avail);
        let rect = if let Some(parent) = parent_rect {
            menu_view::cascade(
                parent,
                anchor_or_row,
                panel.size(),
                self.work_area,
                0,
                self.dpi,
            )
        } else {
            menu_view::place(panel.size(), anchor_or_row, self.work_area, 0)
        };
        let popup = PopupSurface::create(event_loop, "Velocity Menu", rect, level == Level::Bar)?;
        let hot = if keyboard_opened {
            menu_view::first_selectable(&tree.rows)
        } else {
            None
        };
        self.popups.push(PopupPanel {
            popup,
            tree,
            metrics,
            panel,
            rect,
            state: State {
                hot,
                open: false,
                level,
            },
            show_mnemonics: keyboard_opened,
        });
        let idx = self.popups.len() - 1;
        self.paint_popup(painter, idx);
        Some(())
    }

    fn open_bar_dropdown(
        &mut self,
        event_loop: &ActiveEventLoop,
        painter: &mut MenuPainter,
        app: &dyn AppHandler,
        index: usize,
        keyboard_opened: bool,
    ) -> bool {
        let Some(entry) = self.bar_entries.get(index) else {
            return false;
        };
        let items = model(app, &entry.children);
        let Some(bar) = self.bar.as_mut() else {
            return false;
        };
        bar.hot = Some(index);
        bar.show_mnemonics |= keyboard_opened;
        let item_rect = bar.item_rects[index];
        let anchor = Rect {
            left: bar.rect.left + item_rect.left,
            top: bar.rect.top + item_rect.top,
            right: bar.rect.left + item_rect.right,
            bottom: bar.rect.top + item_rect.bottom,
        };
        self.popups.clear();
        self.paint_bar(painter);
        if items.is_empty() {
            return false;
        }
        self.push_popup(
            event_loop,
            painter,
            Tree::from_items(&items),
            anchor,
            Level::Bar,
            None,
            keyboard_opened,
        )
        .is_some()
    }

    fn open_submenu(
        &mut self,
        event_loop: &ActiveEventLoop,
        painter: &mut MenuPainter,
        depth: usize,
        row_index: usize,
        keyboard_opened: bool,
    ) {
        self.popups.truncate(depth + 1);
        let (sub_tree, parent_rect, row_screen_rect) = {
            let Some(parent) = self.popups.get_mut(depth) else {
                return;
            };
            let Some(sub) = parent
                .tree
                .submenus
                .get(row_index)
                .and_then(|s| s.as_ref())
                .cloned()
            else {
                return;
            };
            parent.state.hot = Some(row_index);
            parent.state.open = true;
            parent.panel.reveal(row_index);
            parent.panel.refit(&parent.tree.rows, parent.metrics);
            let origin = Point {
                x: parent.rect.left,
                y: parent.rect.top,
            };
            let Some(r_rect) = menu_view::row_rect(
                &parent.tree.rows,
                parent.metrics,
                parent.panel,
                origin,
                row_index,
            ) else {
                return;
            };
            (*sub, parent.rect, r_rect)
        };
        self.paint_popup(painter, depth);
        let _ = self.push_popup(
            event_loop,
            painter,
            sub_tree,
            row_screen_rect,
            Level::Submenu,
            Some(parent_rect),
            keyboard_opened,
        );
    }

    pub(super) fn redraw(&mut self, painter: &mut MenuPainter, id: WindowId) {
        if self.bar.as_ref().is_some_and(|b| b.popup.window.id() == id) {
            self.paint_bar(painter);
            return;
        }
        if let Some(idx) = self.popups.iter().position(|p| p.popup.window.id() == id) {
            self.paint_popup(painter, idx);
        }
    }

    fn paint_bar(&mut self, painter: &mut MenuPainter) {
        let Some(bar) = self.bar.as_mut() else {
            return;
        };
        let mut canvas = Canvas::new(bar.rect.width(), bar.rect.height(), self.palette.background);
        let dropdown_open = !self.popups.is_empty();
        let ix = menu_skin::bar_inset_x(self.dpi);
        let iy = menu_skin::bar_inset_y(self.dpi);
        let radius = menu_skin::highlight_radius(self.dpi);
        let pad_x = menu_skin::bar_padding(self.dpi);

        for (i, (entry, rect)) in self.bar_entries.iter().zip(&bar.item_rects).enumerate() {
            if bar.hot == Some(i) {
                let inset =
                    menu_skin::inset_rect(rect.left, rect.top, rect.right, rect.bottom, ix, iy);
                let highlight = if dropdown_open {
                    self.palette.selection
                } else {
                    self.palette.bar_hot
                };
                canvas.fill_rounded(
                    inset.left,
                    inset.top,
                    inset.width(),
                    inset.height(),
                    radius,
                    highlight,
                );
            }
            painter.draw_text(
                &mut canvas,
                &entry.title,
                rect.left + pad_x,
                rect.top,
                rect.height(),
                self.dpi,
                self.palette.text,
                entry.mnemonic,
                bar.show_mnemonics,
            );
        }
        canvas.fill_rect(
            0,
            bar.rect.height() - 1,
            bar.rect.width(),
            1,
            self.palette.separator,
        );
        bar.popup.present(&canvas);
    }

    fn paint_popup(&mut self, painter: &mut MenuPainter, index: usize) {
        let Some(popup) = self.popups.get_mut(index) else {
            return;
        };
        let width = popup.panel.width;
        let height = popup.panel.height;
        let mut canvas = Canvas::new(width, height, self.palette.background);

        let origin = Point { x: 0, y: 0 };
        let ix = menu_skin::popup_inset_x(self.dpi);
        let iy = menu_skin::popup_inset_y(self.dpi);
        let radius = menu_skin::highlight_radius(self.dpi);
        let check_col = menu_skin::check_column(self.dpi);
        let arrow_col = menu_skin::arrow_column(self.dpi);
        let sep_inset = menu_skin::separator_inset(self.dpi);
        let shortcut_color = menu_skin::mix(self.palette.text, self.palette.background, 0.65);

        let end = (popup.panel.offset + popup.panel.visible_rows).min(popup.tree.rows.len());
        for row_idx in popup.panel.offset..end {
            let Some(rect) = menu_view::row_rect(
                &popup.tree.rows,
                popup.metrics,
                popup.panel,
                origin,
                row_idx,
            ) else {
                continue;
            };
            let row = &popup.tree.rows[row_idx];
            if row.kind == Kind::Separator {
                let rule_y = rect.top + rect.height() / 2;
                canvas.fill_rect(
                    sep_inset,
                    rule_y,
                    (width - 2 * sep_inset).max(0),
                    1,
                    self.palette.separator,
                );
                continue;
            }
            if popup.state.hot == Some(row_idx) {
                let inset =
                    menu_skin::inset_rect(rect.left, rect.top, rect.right, rect.bottom, ix, iy);
                let fill = if row.enabled {
                    self.palette.selection
                } else {
                    self.palette.inactive_hot
                };
                canvas.fill_rounded(
                    inset.left,
                    inset.top,
                    inset.width(),
                    inset.height(),
                    radius,
                    fill,
                );
            }
            let fg = if row.enabled {
                self.palette.text
            } else {
                self.palette.disabled
            };
            if row.checked {
                canvas.draw_checkmark(
                    rect.left + check_col / 2,
                    rect.top + rect.height() / 2,
                    self.dpi,
                    fg,
                );
            }
            painter.draw_text(
                &mut canvas,
                &row.text,
                rect.left + check_col,
                rect.top,
                rect.height(),
                self.dpi,
                fg,
                row.mnemonic,
                popup.show_mnemonics,
            );
            if !row.shortcut.is_empty() {
                let (sw, _) = painter.measure_text(&row.shortcut, self.dpi);
                let sx = rect.right - arrow_col - sw;
                let sc = if row.enabled {
                    shortcut_color
                } else {
                    self.palette.disabled
                };
                painter.draw_text(
                    &mut canvas,
                    &row.shortcut,
                    sx,
                    rect.top,
                    rect.height(),
                    self.dpi,
                    sc,
                    None,
                    false,
                );
            }
            if row.kind == Kind::Submenu {
                canvas.draw_chevron(
                    rect.right - arrow_col / 2,
                    rect.top + rect.height() / 2,
                    self.dpi,
                    fg,
                );
            }
        }
        canvas.stroke_border(0, 0, width, height, 1, self.style.border_color);
        popup.popup.present(&canvas);
    }

    pub(super) fn on_cursor_moved(
        &mut self,
        event_loop: &ActiveEventLoop,
        painter: &mut MenuPainter,
        app: &dyn AppHandler,
        id: WindowId,
        x: i32,
        y: i32,
    ) {
        self.cursor.insert(id, (x, y));
        if let Some(bar) = self.bar.as_mut()
            && bar.popup.window.id() == id
        {
            let pt = Point { x, y };
            let hit = bar.item_rects.iter().position(|r| r.contains(pt));
            if hit != bar.hot
                && let Some(idx) = hit
            {
                if !self.popups.is_empty() {
                    let _ = self.open_bar_dropdown(event_loop, painter, app, idx, false);
                } else {
                    bar.hot = Some(idx);
                    self.paint_bar(painter);
                }
            }
            return;
        }
        let Some(depth) = self.popups.iter().position(|p| p.popup.window.id() == id) else {
            return;
        };
        let hit = {
            let p = &self.popups[depth];
            menu_view::hit(
                &p.tree.rows,
                p.metrics,
                p.panel,
                Point { x: 0, y: 0 },
                Point { x, y },
            )
        };
        if let Hit::Row(row_idx) = hit {
            let (changed, open_sub) = {
                let p = &mut self.popups[depth];
                let row = &p.tree.rows[row_idx];
                if row.kind == Kind::Separator {
                    return;
                }
                let changed = p.state.hot != Some(row_idx);
                p.state.hot = Some(row_idx);
                let open_sub = row.kind == Kind::Submenu && row.enabled;
                if !open_sub {
                    p.state.open = false;
                }
                (changed, open_sub)
            };
            if open_sub {
                if self.popups.len() != depth + 2 || !changed {
                    self.open_submenu(event_loop, painter, depth, row_idx, false);
                }
            } else {
                if self.popups.len() > depth + 1 {
                    self.popups.truncate(depth + 1);
                }
                if changed {
                    self.paint_popup(painter, depth);
                }
            }
        }
    }

    pub(super) fn on_mouse_input(
        &mut self,
        event_loop: &ActiveEventLoop,
        painter: &mut MenuPainter,
        app: &dyn AppHandler,
        id: WindowId,
        state: ElementState,
        button: MouseButton,
    ) -> MenuResponse {
        if button != MouseButton::Left && button != MouseButton::Right {
            return MenuResponse::None;
        }
        let Some(&(x, y)) = self.cursor.get(&id) else {
            return MenuResponse::None;
        };
        if self.bar.as_ref().is_some_and(|b| b.popup.window.id() == id) {
            if state != ElementState::Pressed {
                return MenuResponse::None;
            }
            let pt = Point { x, y };
            let hit = self
                .bar
                .as_ref()
                .and_then(|b| b.item_rects.iter().position(|r| r.contains(pt)));
            if let Some(idx) = hit {
                let already_open =
                    !self.popups.is_empty() && self.bar.as_ref().and_then(|b| b.hot) == Some(idx);
                if already_open {
                    self.popups.clear();
                    self.paint_bar(painter);
                } else {
                    let _ = self.open_bar_dropdown(event_loop, painter, app, idx, false);
                }
            }
            return MenuResponse::None;
        }

        let Some(depth) = self.popups.iter().position(|p| p.popup.window.id() == id) else {
            return MenuResponse::None;
        };
        if state != ElementState::Released {
            return MenuResponse::None;
        }
        let hit = {
            let p = &self.popups[depth];
            menu_view::hit(
                &p.tree.rows,
                p.metrics,
                p.panel,
                Point { x: 0, y: 0 },
                Point { x, y },
            )
        };
        if let Hit::Row(row_idx) = hit {
            let (kind, enabled, action) = {
                let p = &self.popups[depth];
                let r = &p.tree.rows[row_idx];
                (r.kind, r.enabled, p.tree.actions[row_idx].clone())
            };
            if !enabled || kind == Kind::Separator {
                return MenuResponse::None;
            }
            if kind == Kind::Submenu {
                self.open_submenu(event_loop, painter, depth, row_idx, false);
                return MenuResponse::None;
            }
            if let Some(action) = action {
                return MenuResponse::Run(action);
            }
            return MenuResponse::Closed;
        }
        MenuResponse::None
    }

    pub(super) fn on_wheel(
        &mut self,
        painter: &mut MenuPainter,
        id: WindowId,
        delta: MouseScrollDelta,
    ) {
        let Some(depth) = self
            .popups
            .iter()
            .position(|p| p.popup.window.id() == id)
            .or_else(|| self.popups.len().checked_sub(1))
        else {
            return;
        };
        let steps = match delta {
            MouseScrollDelta::LineDelta(_, dy) => -(dy.round() as i32),
            MouseScrollDelta::PixelDelta(pos) => -(pos.y / 24.).round() as i32,
        };
        if steps == 0 {
            return;
        }
        let p = &mut self.popups[depth];
        let old = p.panel.offset;
        p.panel.scroll(steps, p.tree.rows.len());
        if p.panel.offset != old {
            p.panel.refit(&p.tree.rows, p.metrics);
            self.paint_popup(painter, depth);
        }
    }

    pub(super) fn on_key(
        &mut self,
        event_loop: &ActiveEventLoop,
        painter: &mut MenuPainter,
        app: &dyn AppHandler,
        physical: PhysicalKey,
        logical: &Key,
        mods: ModifiersState,
    ) -> MenuResponse {
        if matches!(physical, PhysicalKey::Code(KeyCode::F10))
            || matches!(logical, Key::Named(NamedKey::F10))
        {
            return MenuResponse::Closed;
        }
        if mods.alt_key()
            && !mods.control_key()
            && !mods.super_key()
            && let Key::Character(s) = logical
            && let Some(ch) = s.chars().next()
            && let Some(idx) = self.bar_index_for_char(ch)
        {
            let _ = self.open_bar_dropdown(event_loop, painter, app, idx, true);
            return MenuResponse::None;
        }

        // Bar-only navigation when the menu bar is shown without an open dropdown.
        if self.popups.is_empty() {
            let Some(bar) = self.bar.as_mut() else {
                return MenuResponse::Closed;
            };
            bar.show_mnemonics = true;
            let count = self.bar_entries.len();
            if count == 0 {
                return MenuResponse::Closed;
            }
            let current = bar.hot.unwrap_or(0);
            match (logical, physical) {
                (Key::Named(NamedKey::Escape), _) | (_, PhysicalKey::Code(KeyCode::Escape)) => {
                    return MenuResponse::Closed;
                }
                (Key::Named(NamedKey::ArrowLeft), _)
                | (_, PhysicalKey::Code(KeyCode::ArrowLeft)) => {
                    bar.hot = Some((current + count - 1) % count);
                    self.paint_bar(painter);
                }
                (Key::Named(NamedKey::ArrowRight), _)
                | (_, PhysicalKey::Code(KeyCode::ArrowRight)) => {
                    bar.hot = Some((current + 1) % count);
                    self.paint_bar(painter);
                }
                (Key::Named(NamedKey::ArrowDown | NamedKey::Enter | NamedKey::Space), _)
                | (_, PhysicalKey::Code(KeyCode::ArrowDown | KeyCode::Enter | KeyCode::Space)) => {
                    let _ = self.open_bar_dropdown(event_loop, painter, app, current, true);
                }
                (Key::Character(s), _) if !mods.control_key() && !mods.super_key() => {
                    if let Some(ch) = s.chars().next()
                        && let Some(idx) = self.bar_index_for_char(ch)
                    {
                        let _ = self.open_bar_dropdown(event_loop, painter, app, idx, true);
                    }
                }
                _ => {}
            }
            return MenuResponse::None;
        }

        let Some(menu_key) = translate_menu_key(physical, logical, mods) else {
            return MenuResponse::None;
        };
        let depth = self.popups.len() - 1;
        self.popups[depth].show_mnemonics = true;
        let nav = {
            let p = &self.popups[depth];
            menu_view::navigate(menu_key, &p.tree.rows, p.state)
        };
        match nav {
            Nav::Idle => MenuResponse::None,
            Nav::Move(next) => {
                let p = &mut self.popups[depth];
                p.state.hot = next;
                p.state.open = false;
                if let Some(i) = next {
                    p.panel.reveal(i);
                    p.panel.refit(&p.tree.rows, p.metrics);
                }
                self.paint_popup(painter, depth);
                MenuResponse::None
            }
            Nav::Turn(pages) => {
                let p = &mut self.popups[depth];
                let step = p.panel.visible_rows.max(1) as i32 * pages;
                p.panel.scroll(step, p.tree.rows.len());
                p.panel.refit(&p.tree.rows, p.metrics);
                self.paint_popup(painter, depth);
                MenuResponse::None
            }
            Nav::Open(row_idx) => {
                self.open_submenu(event_loop, painter, depth, row_idx, true);
                MenuResponse::None
            }
            Nav::CloseSubmenu => {
                self.popups.truncate(depth + 1);
                self.popups[depth].state.open = false;
                self.paint_popup(painter, depth);
                MenuResponse::None
            }
            Nav::Close => {
                if self.popups.len() > 1 {
                    self.popups.pop();
                    let parent = self.popups.len() - 1;
                    self.popups[parent].state.open = false;
                    self.paint_popup(painter, parent);
                    MenuResponse::None
                } else {
                    MenuResponse::Closed
                }
            }
            Nav::CloseAll => {
                if self.bar.is_some() {
                    self.popups.clear();
                    self.paint_bar(painter);
                    MenuResponse::None
                } else {
                    MenuResponse::Closed
                }
            }
            Nav::Walk(delta) => {
                let count = self.bar_entries.len();
                if count > 0 {
                    let cur = self.bar.as_ref().and_then(|b| b.hot).unwrap_or(0) as i64;
                    let next = (cur + i64::from(delta)).rem_euclid(count as i64) as usize;
                    let _ = self.open_bar_dropdown(event_loop, painter, app, next, true);
                }
                MenuResponse::None
            }
            Nav::Activate(row_idx) => {
                if let Some(action) = self.popups[depth].tree.actions[row_idx].clone() {
                    MenuResponse::Run(action)
                } else {
                    MenuResponse::Closed
                }
            }
        }
    }

    pub(super) fn bar_index_for_char(&self, ch: char) -> Option<usize> {
        self.bar_entries
            .iter()
            .position(|item| item.mnemonic.is_some_and(|m| m.eq_ignore_ascii_case(&ch)))
    }
}

pub(super) fn bar_mnemonic_index(entries: &[MenuEntry], ch: char) -> Option<usize> {
    build_bar_entries(entries)
        .iter()
        .position(|item| item.mnemonic.is_some_and(|m| m.eq_ignore_ascii_case(&ch)))
}

fn translate_menu_key(
    physical: PhysicalKey,
    logical: &Key,
    mods: ModifiersState,
) -> Option<menu_view::Key> {
    Some(match (logical, physical) {
        (Key::Named(NamedKey::ArrowUp), _) | (_, PhysicalKey::Code(KeyCode::ArrowUp)) => {
            menu_view::Key::Up
        }
        (Key::Named(NamedKey::ArrowDown), _) | (_, PhysicalKey::Code(KeyCode::ArrowDown)) => {
            menu_view::Key::Down
        }
        (Key::Named(NamedKey::Home), _) | (_, PhysicalKey::Code(KeyCode::Home)) => {
            menu_view::Key::Home
        }
        (Key::Named(NamedKey::End), _) | (_, PhysicalKey::Code(KeyCode::End)) => {
            menu_view::Key::End
        }
        (Key::Named(NamedKey::PageUp), _) | (_, PhysicalKey::Code(KeyCode::PageUp)) => {
            menu_view::Key::PageUp
        }
        (Key::Named(NamedKey::PageDown), _) | (_, PhysicalKey::Code(KeyCode::PageDown)) => {
            menu_view::Key::PageDown
        }
        (Key::Named(NamedKey::ArrowLeft), _) | (_, PhysicalKey::Code(KeyCode::ArrowLeft)) => {
            menu_view::Key::Left
        }
        (Key::Named(NamedKey::ArrowRight), _) | (_, PhysicalKey::Code(KeyCode::ArrowRight)) => {
            menu_view::Key::Right
        }
        (Key::Named(NamedKey::Enter), _)
        | (_, PhysicalKey::Code(KeyCode::Enter | KeyCode::NumpadEnter)) => menu_view::Key::Enter,
        (Key::Named(NamedKey::Escape), _) | (_, PhysicalKey::Code(KeyCode::Escape)) => {
            menu_view::Key::Escape
        }
        (Key::Character(s), _) if !mods.control_key() && !mods.alt_key() && !mods.super_key() => {
            menu_view::Key::Character(s.chars().next()?)
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FrameContext;

    struct TestApp;
    impl AppHandler for TestApp {
        fn on_frame(&mut self, _: &mut FrameContext<'_>) -> Result<(), String> {
            Ok(())
        }
        fn command_visible(&self, name: &str, _: &str) -> bool {
            name != "hidden_cmd"
        }
        fn command_enabled(&self, name: &str, _: &str) -> bool {
            name != "disabled_cmd"
        }
        fn command_checked(&self, name: &str, _: &str) -> bool {
            name == "checked_cmd"
        }
        fn menu_caption(&self, id: &str) -> Option<&str> {
            (id == "dynamic").then_some("Save All")
        }
    }

    #[test]
    fn menu_model_normalizes_separators_shortcuts_visibility_and_macos_only_actions() {
        let entries = vec![
            MenuEntry {
                caption: "-".into(),
                ..Default::default()
            },
            MenuEntry {
                caption: "Hide Velocity".into(),
                command: Some("native_hide".into()),
                ..Default::default()
            },
            MenuEntry {
                caption: "Placeholder".into(),
                id: "dynamic".into(),
                command: Some("save_all".into()),
                shortcut: Some("super+shift+s".into()),
                mnemonic: Some('S'),
                ..Default::default()
            },
            MenuEntry {
                caption: "-".into(),
                ..Default::default()
            },
            MenuEntry {
                caption: "-".into(),
                ..Default::default()
            },
            MenuEntry {
                caption: "Hidden".into(),
                command: Some("hidden_cmd".into()),
                ..Default::default()
            },
            MenuEntry {
                caption: "Word Wrap".into(),
                command: Some("checked_cmd".into()),
                shortcut_hint: Some("Super+K, Super+W".into()),
                ..Default::default()
            },
            MenuEntry {
                caption: "-".into(),
                ..Default::default()
            },
        ];

        let items = model(&TestApp, &entries);
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].text, "Save All");
        assert_eq!(items[0].shortcut, "Ctrl+Shift+S");
        assert_eq!(items[0].mnemonic, Some('S'));
        assert_eq!(items[1].kind, Kind::Separator);
        assert_eq!(items[2].text, "Word Wrap");
        assert_eq!(items[2].shortcut, "Ctrl+K, Ctrl+W");
        assert!(items[2].checked);
    }

    #[test]
    fn bar_mnemonics_assign_unique_fallback_letters_and_painter_renders_headless() {
        let child = MenuEntry {
            caption: "New File".into(),
            command: Some("new_file".into()),
            ..Default::default()
        };
        let top = vec![
            MenuEntry {
                caption: "File".into(),
                children: vec![child.clone()],
                ..Default::default()
            },
            MenuEntry {
                caption: "Find".into(),
                children: vec![child],
                ..Default::default()
            },
        ];
        let bar = build_bar_entries(&top);
        assert_eq!(bar.len(), 2);
        assert_eq!(bar[0].mnemonic, Some('F'));
        assert_eq!(bar[1].mnemonic, Some('i'));
        assert_eq!(bar_mnemonic_index(&top, 'f'), Some(0));
        assert_eq!(bar_mnemonic_index(&top, 'I'), Some(1));

        let mut painter = MenuPainter::new();
        let (w, h) = painter.measure_text("File", 96);
        assert!(w > 0 && h > 0);
        let palette = menu_skin::menu_palette(true, None, None);
        let mut canvas = Canvas::new(120, 32, palette.background);
        painter.draw_text(
            &mut canvas,
            "File",
            8,
            0,
            32,
            96,
            palette.text,
            Some('F'),
            true,
        );
        assert!(
            canvas
                .pixels
                .iter()
                .any(|&px| px != pack_rgb(palette.background))
        );
    }
}
