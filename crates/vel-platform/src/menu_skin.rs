//! Colors and geometry for the owner-drawn Windows menu bar and menus. Kept
//! free of Win32 so the palette and layout are tested on every platform.
#![cfg_attr(not(windows), allow(dead_code))]

/// sRGB bytes.
pub(crate) type Rgb = [u8; 3];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MenuPalette {
    pub(crate) background: Rgb,
    pub(crate) text: Rgb,
    pub(crate) disabled: Rgb,
    /// The selected row of an inactive window, where a highlight only dims.
    pub(crate) inactive_hot: Rgb,
    pub(crate) separator: Rgb,
    /// Selected row of an active menu: a 30% wash of the accent over the
    /// background, the same strength `quick_panel_row` gives its own selection,
    /// so a highlighted command looks like every list the app draws itself
    /// instead of like a system highlight that reverses its text.
    pub(crate) selection: Rgb,
    /// The hovered or open menu bar item. It is fainter than `selection`, since
    /// the bar only points at the menu and the row is the menu's own choice.
    pub(crate) bar_hot: Rgb,
}

const DARK_BACKGROUND: Rgb = [0x20, 0x20, 0x20];
const LIGHT_BACKGROUND: Rgb = [0xff, 0xff, 0xff];
const DARK_TEXT: Rgb = [0x1a, 0x1a, 0x1a];
const LIGHT_TEXT: Rgb = [0xf2, 0xf2, 0xf2];
const DARK_ACCENT: Rgb = [0x0a, 0x84, 0xff];
const LIGHT_ACCENT: Rgb = [0x00, 0x7a, 0xff];

/// Menus match the title bar: the theme's opaque title-bar background when it
/// has one, otherwise the system's light or dark menu color. Text uses the same
/// luminance cut as the caption text. `accent` is the active theme's accent,
/// which the Windows caller falls back from to the system accent and then to the
/// platform blue. The accent is never painted solid: both highlights mix it into
/// the background, so the menu's own text color stays readable on every theme.
pub(crate) fn menu_palette(
    dark: bool,
    background: Option<[f32; 4]>,
    accent: Option<Rgb>,
) -> MenuPalette {
    let background = background
        .filter(|color| color[3] >= 1.)
        .map(channels)
        .unwrap_or(if dark {
            DARK_BACKGROUND
        } else {
            LIGHT_BACKGROUND
        });
    let accent = accent.unwrap_or(if dark { DARK_ACCENT } else { LIGHT_ACCENT });
    let text = if luminance(background) > 0.55 {
        DARK_TEXT
    } else {
        LIGHT_TEXT
    };
    MenuPalette {
        background,
        text,
        disabled: mix(text, background, 0.45),
        inactive_hot: mix(text, background, 0.12),
        separator: mix(text, background, 0.18),
        selection: mix(accent, background, 0.30),
        bar_hot: mix(accent, background, 0.16),
    }
}

/// Straight sRGB components of a normalized color.
fn channels(color: [f32; 4]) -> Rgb {
    [color[0], color[1], color[2]].map(|v| (v.clamp(0., 1.) * 255.).round() as u8)
}

fn luminance(color: Rgb) -> f32 {
    let [r, g, b] = color.map(|v| f32::from(v) / 255.);
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

/// `amount` of `over` laid on `base`.
pub(crate) fn mix(over: Rgb, base: Rgb, amount: f32) -> Rgb {
    let mut out = base;
    for ((out, over), base) in out.iter_mut().zip(over).zip(base) {
        *out = (f32::from(base) + (f32::from(over) - f32::from(base)) * amount).round() as u8;
    }
    out
}

/// The caption and the shortcut that the native menu label separates with a tab.
pub(crate) fn split_label(label: &str) -> (&str, &str) {
    label.split_once('\t').unwrap_or((label, ""))
}

/// Logical pixels at 96 DPI to physical pixels.
pub(crate) fn px(value: i32, dpi: u32) -> i32 {
    let dpi = i32::try_from(dpi.max(1)).unwrap_or(i32::MAX / 4);
    (value * dpi + 48) / 96
}

pub(crate) fn bar_padding(dpi: u32) -> i32 {
    px(8, dpi)
}

pub(crate) fn check_column(dpi: u32) -> i32 {
    px(24, dpi)
}

pub(crate) fn arrow_column(dpi: u32) -> i32 {
    px(24, dpi)
}

pub(crate) fn shortcut_gap(dpi: u32) -> i32 {
    px(32, dpi)
}

pub(crate) fn separator_inset(dpi: u32) -> i32 {
    px(10, dpi)
}

/// Corner radius of the rounded highlight, matching the app's list rows.
pub(crate) fn highlight_radius(dpi: u32) -> i32 {
    px(6, dpi)
}

/// Space between a menu bar item and its highlight.
pub(crate) fn bar_inset_x(dpi: u32) -> i32 {
    px(4, dpi)
}

pub(crate) fn bar_inset_y(dpi: u32) -> i32 {
    px(2, dpi)
}

/// Space between a popup's edge and a row's highlight, matching the horizontal
/// `surface_inset` the Velocity theme gives `quick_panel_row` so both selections
/// start the same distance from their left edge.
pub(crate) fn popup_inset_x(dpi: u32) -> i32 {
    px(6, dpi)
}

pub(crate) fn popup_inset_y(dpi: u32) -> i32 {
    px(2, dpi)
}

/// A highlight rectangle: the item inset on every side, centered in the item
/// when the item is too small to take the insets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Inset {
    pub(crate) left: i32,
    pub(crate) top: i32,
    pub(crate) right: i32,
    pub(crate) bottom: i32,
}

impl Inset {
    pub(crate) fn width(self) -> i32 {
        self.right - self.left
    }

    pub(crate) fn height(self) -> i32 {
        self.bottom - self.top
    }
}

pub(crate) fn inset_rect(left: i32, top: i32, right: i32, bottom: i32, x: i32, y: i32) -> Inset {
    Inset {
        left: inset_edge(left, right, x).0,
        top: inset_edge(top, bottom, y).0,
        right: inset_edge(left, right, x).1,
        bottom: inset_edge(top, bottom, y).1,
    }
}

fn inset_edge(start: i32, end: i32, amount: i32) -> (i32, i32) {
    if start + amount <= end - amount {
        (start + amount, end - amount)
    } else {
        let center = start + (end - start) / 2;
        (center, center)
    }
}

/// A radius never exceeds half the shorter side of the rectangle it rounds.
pub(crate) fn clamp_radius(width: i32, height: i32, radius: i32) -> i32 {
    let side = width.max(0).min(height.max(0));
    radius.clamp(0, side / 2)
}

/// A menu bar item never asks for more height than the system bar, so the
/// window's frame keeps the size that its client area was computed with.
pub(crate) fn bar_item_size(text: (i32, i32), bar_height: i32, dpi: u32) -> (i32, i32) {
    let height = if bar_height > 1 {
        bar_height - 1
    } else {
        text.1 + 2 * px(3, dpi)
    };
    (text.0 + 2 * bar_padding(dpi), height.max(1))
}

pub(crate) fn popup_item_size(text: (i32, i32), shortcut_width: i32, dpi: u32) -> (i32, i32) {
    let shortcut = if shortcut_width > 0 {
        shortcut_gap(dpi) + shortcut_width
    } else {
        0
    };
    (
        check_column(dpi) + text.0 + shortcut + arrow_column(dpi),
        text.1.max(px(16, dpi)) + 2 * px(5, dpi),
    )
}

pub(crate) fn separator_height(dpi: u32) -> i32 {
    px(9, dpi)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ACCENT: Rgb = [0x00, 0x78, 0xd7];

    #[test]
    fn menus_follow_the_title_bar_and_contrast_with_it() {
        // A dark theme's title bar: light text, a lighter hover, dimmer disabled text.
        let dark = menu_palette(
            true,
            Some([
                0x0d as f32 / 255.,
                0x17 as f32 / 255.,
                0x1e as f32 / 255.,
                1.,
            ]),
            Some(ACCENT),
        );
        assert_eq!(dark.background, [0x0d, 0x17, 0x1e]);
        assert_eq!(dark.text, LIGHT_TEXT);
        let sum = |c: Rgb| c.iter().map(|&v| u32::from(v)).sum::<u32>();
        assert!(sum(dark.background) < sum(dark.inactive_hot));
        assert!(sum(dark.inactive_hot) < sum(dark.disabled));
        assert!(sum(dark.disabled) < sum(dark.text));
        // A light theme's title bar: dark text even when the system is dark.
        let light = menu_palette(true, Some([0.96, 0.96, 0.96, 1.]), None);
        assert_eq!(light.text, DARK_TEXT);
        assert!(sum(light.inactive_hot) < sum(light.background));
        // No theme color, or a translucent one: the system appearance decides.
        assert_eq!(menu_palette(true, None, None).background, DARK_BACKGROUND);
        assert_eq!(menu_palette(false, None, None).background, LIGHT_BACKGROUND);
        assert_eq!(
            menu_palette(false, Some([0., 0., 0., 0.5]), None).background,
            LIGHT_BACKGROUND
        );
    }

    #[test]
    fn selection_is_the_accent_washed_over_the_background() {
        let sum = |c: Rgb| c.iter().map(|&v| i32::from(v)).sum::<i32>();
        let blueness = |c: Rgb| i32::from(c[2]) - (i32::from(c[0]) + i32::from(c[1])) / 2;
        let distance = |a: Rgb, b: Rgb| {
            a.iter()
                .zip(b)
                .map(|(&x, y)| (i32::from(x) - i32::from(y)).abs())
                .sum::<i32>()
        };
        // Every channel of a wash lies between the background and the accent,
        // and the wash is neither of them.
        let between = |wash: Rgb, base: Rgb, accent: Rgb| {
            let inside = wash
                .iter()
                .zip(base)
                .zip(accent)
                .all(|((&wash, base), accent)| {
                    let (low, high) = (base.min(accent), base.max(accent));
                    wash >= low && wash <= high
                });
            inside && wash != base && wash != accent
        };
        // A light theme: a pale blue wash that keeps the dark text, so nothing
        // is reversed the way a solid accent forced white text.
        let light = menu_palette(false, None, Some(ACCENT));
        assert!(between(light.selection, light.background, ACCENT));
        assert!(blueness(light.selection) > blueness(light.background));
        assert_eq!(light.text, DARK_TEXT);
        // The bar's own hover is the same wash, only fainter: closer to the
        // background than the selected row is.
        assert!(between(light.bar_hot, light.background, ACCENT));
        assert!(
            distance(light.bar_hot, light.background) < distance(light.selection, light.background)
        );
        // A dark theme: the wash lifts the row off the darker background
        // instead of darkening it.
        let dark = menu_palette(true, None, Some(ACCENT));
        assert!(sum(dark.selection) > sum(dark.background));
        assert!(between(dark.selection, dark.background, ACCENT));
        assert!(
            distance(dark.bar_hot, dark.background) < distance(dark.selection, dark.background)
        );
        assert_eq!(dark.text, LIGHT_TEXT);
        // The system accent is optional: the platform blue stands in.
        assert_eq!(
            menu_palette(true, None, None).selection,
            mix(DARK_ACCENT, DARK_BACKGROUND, 0.30)
        );
        assert_eq!(
            menu_palette(false, None, None).selection,
            mix(LIGHT_ACCENT, LIGHT_BACKGROUND, 0.30)
        );
        assert_eq!(
            menu_palette(false, None, None).bar_hot,
            mix(LIGHT_ACCENT, LIGHT_BACKGROUND, 0.16)
        );
    }

    #[test]
    fn highlights_are_inset_inside_their_item() {
        let item = (0, 0, 200, 26);
        let highlight = inset_rect(item.0, item.1, item.2, item.3, 5, 3);
        assert_eq!(
            highlight,
            Inset {
                left: 5,
                top: 3,
                right: 195,
                bottom: 23
            }
        );
        assert_eq!((highlight.width(), highlight.height()), (190, 20));
        // An item narrower than the insets collapses to its center, never inverts.
        let tiny = inset_rect(0, 0, 6, 20, 5, 3);
        assert_eq!((tiny.width(), tiny.height()), (0, 14));
        // The bar keeps its system height, so the highlight is inset vertically.
        let bar = inset_rect(0, 0, 56, 19, 4, 2);
        assert_eq!(
            bar,
            Inset {
                left: 4,
                top: 2,
                right: 52,
                bottom: 17
            }
        );
    }

    #[test]
    fn highlights_line_up_with_the_apps_list_rows() {
        // The radius and the horizontal inset are the ones `quick_panel_row`
        // takes from the Velocity theme.
        assert_eq!(highlight_radius(96), 6);
        assert_eq!(popup_inset_x(96), 6);
        assert_eq!(popup_inset_y(96), 2);
        // The bar keeps its own tighter insets, because the system fixes the
        // height it has to live in.
        assert_eq!((bar_inset_x(96), bar_inset_y(96)), (4, 2));
        // The same values scale with the display.
        assert_eq!(highlight_radius(144), 9);
        assert_eq!((popup_inset_x(144), popup_inset_y(144)), (9, 3));
    }

    #[test]
    fn radii_are_clamped_to_half_the_shorter_side() {
        assert_eq!(clamp_radius(190, 20, 5), 5);
        assert_eq!(clamp_radius(10, 8, 9), 4);
        assert_eq!(clamp_radius(190, 20, -3), 0);
        assert_eq!(clamp_radius(0, 0, 5), 0);
    }

    #[test]
    fn labels_and_sizes_scale_with_the_display() {
        assert_eq!(split_label("Save\tCtrl+S"), ("Save", "Ctrl+S"));
        assert_eq!(split_label("文件 (&F)"), ("文件 (&F)", ""));
        assert_eq!(px(8, 96), 8);
        assert_eq!(px(8, 144), 12);
        assert_eq!(bar_item_size((40, 15), 20, 96), (56, 19));
        assert_eq!(bar_item_size((40, 15), 0, 96), (56, 21));
        let plain = popup_item_size((80, 15), 0, 96);
        assert_eq!(plain, (24 + 80 + 24, 26));
        let with_shortcut = popup_item_size((80, 15), 50, 96);
        assert_eq!(with_shortcut.0, plain.0 + 32 + 50);
        let large = popup_item_size((120, 22), 75, 144);
        assert_eq!(large, (36 + 120 + 48 + 75 + 36, 24 + 16));
        assert_eq!(separator_height(144), 14);
    }
}
