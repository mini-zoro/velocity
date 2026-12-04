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
    /// Hovered or open menu bar item, and the selected menu row.
    pub(crate) hot: Rgb,
    pub(crate) separator: Rgb,
}

const DARK_BACKGROUND: Rgb = [0x20, 0x20, 0x20];
const LIGHT_BACKGROUND: Rgb = [0xff, 0xff, 0xff];
const DARK_TEXT: Rgb = [0x1a, 0x1a, 0x1a];
const LIGHT_TEXT: Rgb = [0xf2, 0xf2, 0xf2];

/// Menus match the title bar: the theme's opaque title-bar background when it
/// has one, otherwise the system's light or dark menu color. Text uses the same
/// luminance cut as the caption text.
pub(crate) fn menu_palette(dark: bool, background: Option<[f32; 4]>) -> MenuPalette {
    let background = background
        .filter(|color| color[3] >= 1.)
        .map(|color| [color[0], color[1], color[2]].map(|v| (v.clamp(0., 1.) * 255.).round() as u8))
        .unwrap_or(if dark {
            DARK_BACKGROUND
        } else {
            LIGHT_BACKGROUND
        });
    let [r, g, b] = background.map(|v| f32::from(v) / 255.);
    let luminance = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    let text = if luminance > 0.55 {
        DARK_TEXT
    } else {
        LIGHT_TEXT
    };
    MenuPalette {
        background,
        text,
        disabled: mix(text, background, 0.45),
        hot: mix(text, background, 0.12),
        separator: mix(text, background, 0.18),
    }
}

/// `amount` of `over` laid on `base`.
fn mix(over: Rgb, base: Rgb, amount: f32) -> Rgb {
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
    px(28, dpi)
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
        );
        assert_eq!(dark.background, [0x0d, 0x17, 0x1e]);
        assert_eq!(dark.text, LIGHT_TEXT);
        let sum = |c: Rgb| c.iter().map(|&v| u32::from(v)).sum::<u32>();
        assert!(sum(dark.background) < sum(dark.hot) && sum(dark.hot) < sum(dark.disabled));
        assert!(sum(dark.disabled) < sum(dark.text));
        // A light theme's title bar: dark text even when the system is dark.
        let light = menu_palette(true, Some([0.96, 0.96, 0.96, 1.]));
        assert_eq!(light.text, DARK_TEXT);
        assert!(sum(light.hot) < sum(light.background));
        // No theme color, or a translucent one: the system appearance decides.
        assert_eq!(menu_palette(true, None).background, DARK_BACKGROUND);
        assert_eq!(menu_palette(false, None).background, LIGHT_BACKGROUND);
        assert_eq!(
            menu_palette(false, Some([0., 0., 0., 0.5])).background,
            LIGHT_BACKGROUND
        );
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
        assert_eq!(plain, (28 + 80 + 24, 26));
        let with_shortcut = popup_item_size((80, 15), 50, 96);
        assert_eq!(with_shortcut.0, plain.0 + 32 + 50);
        let large = popup_item_size((120, 22), 75, 144);
        assert_eq!(large, (42 + 120 + 48 + 75 + 36, 24 + 16));
        assert_eq!(separator_height(144), 14);
    }
}
