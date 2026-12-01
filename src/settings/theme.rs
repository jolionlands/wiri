//! Read-only Windows appearance and accessible colors for the native companion.

use std::mem::size_of;

use windows::{
    core::{w, PCWSTR},
    Win32::{
        Foundation::{BOOL, COLORREF, ERROR_SUCCESS, HWND},
        Graphics::{
            Dwm::{
                DwmGetColorizationColor, DwmSetWindowAttribute, DWMWA_BORDER_COLOR,
                DWMWA_CAPTION_COLOR, DWMWA_COLOR_DEFAULT, DWMWA_TEXT_COLOR,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
            },
            Gdi::{
                GetSysColor, COLOR_GRAYTEXT, COLOR_HIGHLIGHT, COLOR_HIGHLIGHTTEXT, COLOR_WINDOW,
                COLOR_WINDOWFRAME, COLOR_WINDOWTEXT,
            },
        },
        System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD},
        UI::{
            Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW},
            WindowsAndMessaging::{SystemParametersInfoW, SPI_GETHIGHCONTRAST},
        },
    },
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Appearance {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Theme {
    pub canvas: COLORREF,
    pub surface: COLORREF,
    pub raised: COLORREF,
    pub border: COLORREF,
    pub text: COLORREF,
    pub muted: COLORREF,
    pub accent: COLORREF,
    pub accent_text: COLORREF,
    pub selection: COLORREF,
    pub selection_text: COLORREF,
    pub dark: bool,
    pub high_contrast: bool,
}

impl Theme {
    /// Snapshot user appearance and accent preferences; no Windows setting is changed.
    pub fn load(appearance: Appearance) -> Self {
        if let Some(colors) = high_contrast_colors() {
            return from_settings(appearance, true, colors.highlight, Some(colors));
        }
        let system_light = registry_dword(
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("AppsUseLightTheme"),
        )
        .unwrap_or(1)
            != 0;
        let mut argb = 0;
        let mut opaque = BOOL::default();
        // DWM returns AARRGGBB, unlike the registry's AABBGGRR AccentColor.
        let accent = if unsafe { DwmGetColorizationColor(&mut argb, &mut opaque) }.is_ok() {
            argb_to_colorref(argb)
        } else {
            registry_dword(w!("Software\\Microsoft\\Windows\\DWM"), w!("AccentColor"))
                .map(abgr_to_colorref)
                .unwrap_or_else(|| rgb(0x00, 0x78, 0xd4))
        };
        from_settings(appearance, system_light, accent, None)
    }

    /// Older Windows versions can reject these documented attributes; their
    /// normal titlebar remains usable. High contrast restores OS-owned colors.
    pub fn apply_titlebar(&self, window: HWND) {
        let dark = BOOL(i32::from(self.dark && !self.high_contrast));
        let default = COLORREF(DWMWA_COLOR_DEFAULT);
        let (caption, text, border) = if self.high_contrast {
            (default, default, default)
        } else {
            (self.canvas, self.text, self.border)
        };
        unsafe {
            let _ = DwmSetWindowAttribute(
                window,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                (&dark as *const BOOL).cast(),
                size_of::<BOOL>() as u32,
            );
            for (attribute, color) in [
                (DWMWA_CAPTION_COLOR, caption),
                (DWMWA_TEXT_COLOR, text),
                (DWMWA_BORDER_COLOR, border),
            ] {
                let _ = DwmSetWindowAttribute(
                    window,
                    attribute,
                    (&color as *const COLORREF).cast(),
                    size_of::<COLORREF>() as u32,
                );
            }
        }
    }
}

#[derive(Clone, Copy)]
struct SystemColors {
    window: COLORREF,
    window_text: COLORREF,
    frame: COLORREF,
    gray_text: COLORREF,
    highlight: COLORREF,
    highlight_text: COLORREF,
}

fn from_settings(
    appearance: Appearance,
    system_light: bool,
    accent: COLORREF,
    high_contrast: Option<SystemColors>,
) -> Theme {
    if let Some(colors) = high_contrast {
        // Keep text on COLOR_WINDOW throughout, rather than inventing tints or
        // combining a user-chosen window foreground with a different background.
        return Theme {
            canvas: colors.window,
            surface: colors.window,
            raised: colors.window,
            border: colors.frame,
            text: colors.window_text,
            muted: colors.gray_text,
            accent: colors.highlight,
            accent_text: colors.highlight_text,
            selection: colors.highlight,
            selection_text: colors.highlight_text,
            dark: relative_luminance(colors.window) < 0.5,
            high_contrast: true,
        };
    }
    let dark = match appearance {
        Appearance::System => !system_light,
        Appearance::Light => false,
        Appearance::Dark => true,
    };
    let (canvas, surface, raised, border, text, muted) = if dark {
        (0x20, 0x2b, 0x33, 0x92, 0xf5, 0xc0)
    } else {
        (0xf3, 0xff, 0xf9, 0x85, 0x1a, 0x5d)
    };
    let surface = rgb(surface, surface, surface);
    let text = rgb(text, text, text);
    Theme {
        canvas: rgb(canvas, canvas, canvas),
        surface,
        raised: rgb(raised, raised, raised),
        border: rgb(border, border, border),
        text,
        muted: rgb(muted, muted, muted),
        accent,
        accent_text: contrasting_text(accent),
        selection: tint(surface, accent, if dark { 20 } else { 12 }),
        selection_text: text,
        dark,
        high_contrast: false,
    }
}

fn registry_dword(subkey: PCWSTR, name: PCWSTR) -> Option<u32> {
    let mut value = 0u32;
    let mut bytes = size_of::<u32>() as u32;
    let result = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            subkey,
            name,
            RRF_RT_REG_DWORD,
            None,
            Some((&mut value as *mut u32).cast()),
            Some(&mut bytes),
        )
    };
    (result == ERROR_SUCCESS && bytes == size_of::<u32>() as u32).then_some(value)
}

fn high_contrast_colors() -> Option<SystemColors> {
    let mut settings = HIGHCONTRASTW {
        cbSize: size_of::<HIGHCONTRASTW>() as u32,
        ..Default::default()
    };
    unsafe {
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            settings.cbSize,
            Some((&mut settings as *mut HIGHCONTRASTW).cast()),
            Default::default(),
        )
        .ok()?;
        // lpszDefaultScheme is borrowed. Microsoft's WinForms implementation
        // corrects the HIGHCONTRASTW docs: Windows retains this stable pointer,
        // so callers must not free it. We only inspect the flags.
        // https://github.com/dotnet/winforms/blob/main/src/System.Private.Windows.Core/src/Windows/Win32/PInvokeCore.SystemParametersInfo.cs#L44-L45
        settings
            .dwFlags
            .contains(HCF_HIGHCONTRASTON)
            .then(|| SystemColors {
                window: COLORREF(GetSysColor(COLOR_WINDOW)),
                window_text: COLORREF(GetSysColor(COLOR_WINDOWTEXT)),
                frame: COLORREF(GetSysColor(COLOR_WINDOWFRAME)),
                gray_text: COLORREF(GetSysColor(COLOR_GRAYTEXT)),
                highlight: COLORREF(GetSysColor(COLOR_HIGHLIGHT)),
                highlight_text: COLORREF(GetSysColor(COLOR_HIGHLIGHTTEXT)),
            })
    }
}

fn rgb(red: u8, green: u8, blue: u8) -> COLORREF {
    COLORREF(u32::from(red) | (u32::from(green) << 8) | (u32::from(blue) << 16))
}

fn argb_to_colorref(color: u32) -> COLORREF {
    rgb((color >> 16) as u8, (color >> 8) as u8, color as u8)
}

fn abgr_to_colorref(color: u32) -> COLORREF {
    COLORREF(color & 0x00ffffff)
}

fn tint(background: COLORREF, accent: COLORREF, percent: u32) -> COLORREF {
    let channel = |shift: u32| {
        let background = (background.0 >> shift) & 255;
        let accent = (accent.0 >> shift) & 255;
        ((background * (100 - percent) + accent * percent + 50) / 100) as u8
    };
    rgb(channel(0), channel(8), channel(16))
}

fn relative_luminance(color: COLORREF) -> f64 {
    let linear = |byte: u32| {
        let value = f64::from(byte) / 255.0;
        if value <= 0.04045 {
            value / 12.92
        } else {
            ((value + 0.055) / 1.055).powf(2.4)
        }
    };
    linear(color.0 & 255) * 0.2126
        + linear((color.0 >> 8) & 255) * 0.7152
        + linear((color.0 >> 16) & 255) * 0.0722
}

fn contrasting_text(background: COLORREF) -> COLORREF {
    // This crossover selects the better black/white WCAG contrast (at least 4.5:1).
    if relative_luminance(background) > 0.179 {
        rgb(0, 0, 0)
    } else {
        rgb(255, 255, 255)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn luminance(color: COLORREF) -> f64 {
        let linear = |byte: u32| {
            let value = f64::from(byte) / 255.0;
            if value <= 0.04045 {
                value / 12.92
            } else {
                ((value + 0.055) / 1.055).powf(2.4)
            }
        };
        linear(color.0 & 255) * 0.2126
            + linear((color.0 >> 8) & 255) * 0.7152
            + linear((color.0 >> 16) & 255) * 0.0722
    }

    fn contrast(foreground: COLORREF, background: COLORREF) -> f64 {
        let first = luminance(foreground);
        let second = luminance(background);
        (first.max(second) + 0.05) / (first.min(second) + 0.05)
    }

    #[test]
    fn argb_and_registry_abgr_become_actual_win32_colorrefs() {
        // Red and blue swap when a DWM ARGB value is handed directly to GDI.
        assert_eq!(rgb(0x12, 0x78, 0xd4), COLORREF(0x00d47812));
        assert_eq!(argb_to_colorref(0x7f1278d4), COLORREF(0x00d47812));
        assert_eq!(abgr_to_colorref(0x80d47812), COLORREF(0x00d47812));
        assert_eq!(argb_to_colorref(0xff0078d4), COLORREF(0x00d47800));
        assert_eq!(abgr_to_colorref(4_292_114_432), COLORREF(0x00d47800));
    }

    #[test]
    fn forced_palettes_ignore_system_preference_and_keep_text_and_boundaries_readable() {
        let accent = COLORREF(0x00d47800);
        for (appearance, dark, canvas, surface) in [
            (Appearance::Light, false, 0x00f3f3f3, 0x00ffffff),
            (Appearance::Dark, true, 0x00202020, 0x002b2b2b),
        ] {
            let theme = from_settings(appearance, true, accent, None);
            assert_eq!(theme, from_settings(appearance, false, accent, None));
            assert_eq!(theme.dark, dark);
            assert!(!theme.high_contrast);
            assert_eq!(theme.canvas, COLORREF(canvas));
            assert_eq!(theme.surface, COLORREF(surface));
            assert_eq!(theme.accent, accent);
            for background in [theme.canvas, theme.surface, theme.raised] {
                assert!(contrast(theme.text, background) >= 7.0, "{theme:?}");
                assert!(contrast(theme.muted, background) >= 4.5, "{theme:?}");
                assert!(contrast(theme.border, background) >= 3.0, "{theme:?}");
            }
            assert!(contrast(theme.accent_text, theme.accent) >= 4.5);
            assert!(contrast(theme.selection_text, theme.selection) >= 4.5);
        }
    }

    #[test]
    fn system_preference_resolves_to_the_corresponding_forced_palette() {
        let accent = COLORREF(0x004eaf9e);
        for (system_light, expected) in [(true, Appearance::Light), (false, Appearance::Dark)] {
            assert_eq!(
                from_settings(Appearance::System, system_light, accent, None),
                from_settings(expected, !system_light, accent, None)
            );
        }
    }

    #[test]
    fn extreme_accent_colors_keep_selection_and_accent_text_readable() {
        for appearance in [Appearance::Light, Appearance::Dark] {
            for accent in [0, 0xffffff, 0x0000ff, 0x00ff00, 0xff0000, 0x808080] {
                let theme = from_settings(appearance, true, COLORREF(accent), None);
                assert!(
                    contrast(theme.accent_text, theme.accent) >= 4.5,
                    "{theme:?}"
                );
                assert!(
                    contrast(theme.selection_text, theme.selection) >= 4.5,
                    "{theme:?}"
                );
            }
        }
        let light = from_settings(Appearance::Light, true, COLORREF(0x00d47800), None);
        let dark = from_settings(Appearance::Dark, true, COLORREF(0x00d47800), None);
        assert_ne!(light.selection, light.surface);
        assert_ne!(dark.selection, dark.surface);
        assert_ne!(light.selection, light.accent);
        assert_ne!(dark.selection, dark.accent);
    }

    #[test]
    fn high_contrast_projects_system_selection_pairs_and_overrides_forced_appearance() {
        let colors = SystemColors {
            window: COLORREF(0x00101010),
            window_text: COLORREF(0x00e0e0e0),
            frame: COLORREF(0x00aaaaaa),
            gray_text: COLORREF(0x00bbbbbb),
            highlight: COLORREF(0x00302010),
            highlight_text: COLORREF(0x00f0f0f0),
        };
        let theme = from_settings(Appearance::Light, true, COLORREF(0x000000ff), Some(colors));
        assert!(theme.high_contrast);
        assert!(theme.dark);
        assert_eq!(theme.canvas, colors.window);
        assert_eq!(theme.surface, colors.window);
        assert_eq!(theme.raised, colors.window);
        assert_eq!(theme.text, colors.window_text);
        assert_eq!(theme.muted, colors.gray_text);
        assert_eq!(theme.border, colors.frame);
        assert_eq!(theme.accent, colors.highlight);
        assert_eq!(theme.accent_text, colors.highlight_text);
        assert_eq!(theme.selection, colors.highlight);
        assert_eq!(theme.selection_text, colors.highlight_text);
        assert_eq!(
            theme,
            from_settings(Appearance::Dark, false, COLORREF(0), Some(colors))
        );
        let bright = SystemColors {
            window: COLORREF(0xffffff),
            ..colors
        };
        assert!(!from_settings(Appearance::Dark, false, COLORREF(0), Some(bright)).dark);
    }

    #[test]
    fn system_load_returns_only_gdi_rgb_values_without_changing_user_settings() {
        let theme = Theme::load(Appearance::System);
        for color in [
            theme.canvas,
            theme.surface,
            theme.raised,
            theme.border,
            theme.text,
            theme.muted,
            theme.accent,
            theme.accent_text,
            theme.selection,
            theme.selection_text,
        ] {
            assert_eq!(color.0 & 0xff000000, 0, "{theme:?}");
        }
    }

    #[test]
    fn repeated_system_snapshots_keep_heap_allocations_and_all_appearance_modes_usable() {
        // Settings reloads appearance on initialization, refresh and OS theme
        // notifications, with normal UI heap activity between those snapshots.
        let mut snapshots = Vec::with_capacity(128);
        for index in 0..128 {
            let appearance = [Appearance::System, Appearance::Light, Appearance::Dark][index % 3];
            let theme = Theme::load(appearance);
            if !theme.high_contrast {
                match appearance {
                    Appearance::Light => assert!(!theme.dark),
                    Appearance::Dark => assert!(theme.dark),
                    Appearance::System => {}
                }
            }
            let text = format!("snapshot {index}: {theme:?}").repeat(4);
            assert!(text.starts_with(&format!("snapshot {index}:")));
            snapshots.push(theme);
        }
        assert_eq!(snapshots.len(), 128);
    }

    #[test]
    fn high_contrast_scheme_pointer_is_stable_across_borrowed_snapshots() {
        // Observe the OS-owned identity without dereferencing or freeing it.
        // A pointer being heap-valid does not transfer ownership to the caller.
        let query_pointer = || {
            let mut settings = HIGHCONTRASTW {
                cbSize: size_of::<HIGHCONTRASTW>() as u32,
                ..Default::default()
            };
            unsafe {
                SystemParametersInfoW(
                    SPI_GETHIGHCONTRAST,
                    settings.cbSize,
                    Some((&mut settings as *mut HIGHCONTRASTW).cast()),
                    Default::default(),
                )
                .unwrap();
            }
            settings.lpszDefaultScheme
        };
        let original = query_pointer();
        for _ in 0..16 {
            let _snapshot = Theme::load(Appearance::System);
            assert_eq!(query_pointer(), original);
        }
    }
}
