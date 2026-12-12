//! Colors and typefaces. Warm paper surfaces, ink text, and one terracotta
//! accent that marks the current choice and nothing else.

use gpui_kit::{Font, FontFallbacks, FontFeatures, FontStyle, FontWeight, Rgba, WindowAppearance, rgb, rgba};

use myuri_core::config::ThemeChoice;

#[derive(Clone, Copy)]
pub struct Palette {
    pub surface: Rgba,
    /// Surfaces that sit on top of `surface`, such as the input box.
    pub raised: Rgba,
    pub ink: Rgba,
    pub muted: Rgba,
    pub faint: Rgba,
    pub hairline: Rgba,
    /// Background of the row under the pointer or keyboard selection.
    pub selected: Rgba,
    pub accent: Rgba,
    /// System contrast themes supply both colors as a pair.
    pub primary: Rgba,
    pub primary_ink: Rgba,
    /// The accent thinned out, for the moment a row is chosen.
    pub accent_wash: Rgba,
}

thread_local! {
    static ACCESS: std::cell::Cell<(bool, bool)> = const { std::cell::Cell::new((false,true)) };
}

fn update_accessibility() {
    use windows::Win32::Foundation::BOOL;
    use windows::Win32::UI::Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW};
    use windows::Win32::UI::WindowsAndMessaging::{
        SPI_GETCLIENTAREAANIMATION, SPI_GETHIGHCONTRAST, SystemParametersInfoW,
    };
    let mut contrast = HIGHCONTRASTW {
        cbSize: size_of::<HIGHCONTRASTW>() as u32,
        ..Default::default()
    };
    let mut motion = BOOL(1);
    unsafe {
        let high = SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            contrast.cbSize,
            Some(std::ptr::from_mut(&mut contrast).cast()),
            Default::default(),
        )
        .is_ok()
            && contrast.dwFlags.contains(HCF_HIGHCONTRASTON);
        let animate = SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some(std::ptr::from_mut(&mut motion).cast()),
            Default::default(),
        )
        .is_ok()
            && motion.as_bool();
        ACCESS.set((high, animate));
    }
}

pub fn animations() -> bool {
    ACCESS.get().1
}

pub fn palette(dark: bool) -> Palette {
    if ACCESS.get().0 {
        use windows::Win32::Graphics::Gdi::{
            COLOR_HIGHLIGHT, COLOR_HIGHLIGHTTEXT, COLOR_HOTLIGHT, COLOR_WINDOW, COLOR_WINDOWTEXT, GetSysColor,
        };
        let system = |index| rgb(unsafe { GetSysColor(index) }.swap_bytes() >> 8);
        let ink = system(COLOR_WINDOWTEXT);
        let surface = system(COLOR_WINDOW);
        let mut selected = ink;
        selected.a = 0.15;
        return Palette {
            surface,
            raised: surface,
            ink,
            muted: ink,
            faint: ink,
            hairline: ink,
            selected,
            primary: system(COLOR_HIGHLIGHT),
            primary_ink: system(COLOR_HIGHLIGHTTEXT),
            accent: system(COLOR_HOTLIGHT),
            accent_wash: selected,
        };
    }
    if dark {
        Palette {
            surface: rgb(0x262624),
            raised: rgb(0x30302E),
            ink: rgb(0xF0EEE6),
            muted: rgb(0xC2BEB4),
            faint: rgb(0xABA79D),
            hairline: rgb(0x3D3C38),
            selected: rgb(0x343330),
            accent: rgb(0xFFAF91),
            primary: rgb(0xA94727),
            primary_ink: rgb(0xFFFFFF),
            accent_wash: rgba(0xD977572B),
        }
    } else {
        Palette {
            surface: rgb(0xFAF9F5),
            raised: rgb(0xFFFFFF),
            ink: rgb(0x1F1E1D),
            muted: rgb(0x57564F),
            faint: rgb(0x686760),
            hairline: rgb(0xE3E1D7),
            selected: rgb(0xEFEDE3),
            accent: rgb(0x973915),
            primary: rgb(0xAD4825),
            primary_ink: rgb(0xFFFFFF),
            accent_wash: rgba(0xC9644220),
        }
    }
}

pub fn is_dark(choice: ThemeChoice, system: WindowAppearance) -> bool {
    match choice {
        ThemeChoice::Light => false,
        ThemeChoice::Dark => true,
        ThemeChoice::System => {
            matches!(system, WindowAppearance::Dark | WindowAppearance::VibrantDark)
        }
    }
}

/// Make the component library's own widgets (the input box, Markdown) match.
pub fn apply_to_components(dark: bool, cx: &mut gpui_kit::App) {
    use gpui_kit::component::theme::{Theme, ThemeMode};
    update_accessibility();
    let dark = if ACCESS.get().0 {
        let ink = palette(dark).ink;
        ink.r * 0.213 + ink.g * 0.715 + ink.b * 0.072 > 0.5
    } else {
        dark
    };
    Theme::change(if dark { ThemeMode::Dark } else { ThemeMode::Light }, None, cx);
    let palette = palette(dark);
    let theme = Theme::global_mut(cx);
    theme.font_family = "Segoe UI".into();
    theme.mono_font_family = "Consolas".into();
    theme.colors.background = palette.surface.into();
    theme.colors.foreground = palette.ink.into();
    theme.colors.muted_foreground = palette.faint.into();
    theme.colors.border = palette.hairline.into();
    theme.colors.caret = palette.accent.into();
    theme.colors.link = palette.accent.into();
    theme.colors.link_hover = palette.accent.into();
    theme.colors.link_active = palette.accent.into();
    theme.colors.selection = palette.accent_wash.into();
}

fn face(family: &'static str, alternate: &'static str, chinese: &'static str) -> Font {
    Font {
        family: family.into(),
        features: FontFeatures::default(),
        fallbacks: Some(FontFallbacks::from_fonts(vec![
            alternate.into(),
            chinese.into(),
            "Microsoft YaHei UI".into(),
            "Segoe UI Symbol".into(),
            "Segoe UI Emoji".into(),
        ])),
        weight: FontWeight::NORMAL,
        style: FontStyle::Normal,
    }
}

/// Controls and dense interface text.
pub fn sans() -> Font {
    face("Segoe UI", "Anthropic Sans Text", "Noto Sans SC")
}

/// The user's own words and anything meant to be read.
pub fn serif() -> Font {
    face("Georgia", "Anthropic Serif Text", "Noto Serif SC")
}

/// Typed input and key hints.
pub fn mono() -> Font {
    face("Consolas", "Cascadia Mono", "Noto Sans SC")
}

/// The hint shown when the pointer rests on a button that is only an icon.
pub fn tip(text: &'static str) -> impl Fn(&mut gpui_kit::Window, &mut gpui_kit::App) -> gpui_kit::AnyView + 'static {
    move |window, cx| gpui_kit::component::tooltip::Tooltip::new(text).build(window, cx)
}
pub fn details(text: String) -> impl Fn(&mut gpui_kit::Window, &mut gpui_kit::App) -> gpui_kit::AnyView + 'static {
    move |window, cx| gpui_kit::component::tooltip::Tooltip::new(text.clone()).build(window, cx)
}
