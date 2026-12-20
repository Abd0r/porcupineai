//! Multi-theme palette system for the Porcupine cockpit HUD.
//!
//! Ships 8 curated built-in themes (`ember-neon`/`dark`, `emerald-cyber`,
//! `synthwave`, `tokyo-night`, `catppuccin-mocha`, `rose-pine`, `nord-frost`,
//! `light`). Every render path in `porcupine-tui` reads from [`current`], so
//! `/theme <name>` repaints the entire cockpit live.

use ratatui::style::{Color, Modifier, Style};
use std::sync::{OnceLock, RwLock};

/// Default Ember Neon constants (preserved for compatibility & tests).
pub const BG: Color = Color::Rgb(11, 11, 14);
pub const PANEL: Color = Color::Rgb(18, 18, 22);
pub const BORDER: Color = Color::Rgb(52, 52, 60);
pub const ACCENT: Color = Color::Rgb(255, 122, 51);
pub const SUCCESS: Color = Color::Rgb(52, 211, 153);
pub const WARNING: Color = Color::Rgb(251, 191, 36);
pub const ERROR: Color = Color::Rgb(248, 113, 113);
pub const TEXT: Color = Color::Rgb(228, 228, 231);
pub const MUTED: Color = Color::Rgb(161, 161, 170);

pub const BG_RGB: (u8, u8, u8) = (11, 11, 14);
pub const PANEL_RGB: (u8, u8, u8) = (18, 18, 22);
pub const BORDER_RGB: (u8, u8, u8) = (52, 52, 60);
pub const ACCENT_RGB: (u8, u8, u8) = (255, 122, 51);
pub const SUCCESS_RGB: (u8, u8, u8) = (52, 211, 153);
pub const WARNING_RGB: (u8, u8, u8) = (251, 191, 36);
pub const ERROR_RGB: (u8, u8, u8) = (248, 113, 113);
pub const TEXT_RGB: (u8, u8, u8) = (228, 228, 231);
pub const MUTED_RGB: (u8, u8, u8) = (161, 161, 170);

/// Complete color palette for one TUI theme.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    pub name: &'static str,
    pub bg: Color,
    pub panel: Color,
    pub border: Color,
    pub accent: Color,
    pub secondary: Color,
    pub success: Color,
    pub warning: Color,
    pub error: Color,
    pub text: Color,
    pub muted: Color,
    pub selected_bg: Color,
}

pub const EMBER_NEON: Palette = Palette {
    name: "ember-neon",
    bg: BG,
    panel: PANEL,
    border: BORDER,
    accent: ACCENT,
    secondary: Color::Rgb(56, 189, 248),
    success: SUCCESS,
    warning: WARNING,
    error: ERROR,
    text: TEXT,
    muted: MUTED,
    selected_bg: Color::Rgb(45, 31, 24),
};

pub const EMERALD_CYBER: Palette = Palette {
    name: "emerald-cyber",
    bg: Color::Rgb(10, 12, 12),
    panel: Color::Rgb(16, 21, 20),
    border: Color::Rgb(40, 56, 51),
    accent: Color::Rgb(32, 214, 148),
    secondary: Color::Rgb(212, 175, 106),
    success: Color::Rgb(110, 231, 183),
    warning: Color::Rgb(245, 185, 66),
    error: Color::Rgb(244, 114, 130),
    text: Color::Rgb(230, 236, 234),
    muted: Color::Rgb(146, 163, 157),
    selected_bg: Color::Rgb(19, 44, 36),
};

pub const SYNTHWAVE: Palette = Palette {
    name: "synthwave",
    bg: Color::Rgb(12, 10, 20),
    panel: Color::Rgb(20, 17, 32),
    border: Color::Rgb(54, 46, 78),
    accent: Color::Rgb(255, 77, 157),
    secondary: Color::Rgb(72, 219, 251),
    success: Color::Rgb(74, 222, 168),
    warning: Color::Rgb(252, 211, 77),
    error: Color::Rgb(251, 96, 127),
    text: Color::Rgb(235, 233, 245),
    muted: Color::Rgb(156, 150, 184),
    selected_bg: Color::Rgb(48, 24, 54),
};

pub const TOKYO_NIGHT: Palette = Palette {
    name: "tokyo-night",
    bg: Color::Rgb(13, 15, 23),
    panel: Color::Rgb(20, 23, 34),
    border: Color::Rgb(47, 53, 76),
    accent: Color::Rgb(122, 162, 247),
    secondary: Color::Rgb(187, 154, 247),
    success: Color::Rgb(158, 206, 106),
    warning: Color::Rgb(224, 175, 104),
    error: Color::Rgb(247, 118, 142),
    text: Color::Rgb(222, 228, 244),
    muted: Color::Rgb(146, 154, 184),
    selected_bg: Color::Rgb(29, 39, 66),
};

pub const CATPPUCCIN_MOCHA: Palette = Palette {
    name: "catppuccin-mocha",
    bg: Color::Rgb(14, 14, 21),
    panel: Color::Rgb(22, 22, 33),
    border: Color::Rgb(54, 56, 74),
    accent: Color::Rgb(203, 166, 247),
    secondary: Color::Rgb(137, 220, 235),
    success: Color::Rgb(166, 227, 161),
    warning: Color::Rgb(249, 226, 175),
    error: Color::Rgb(243, 139, 168),
    text: Color::Rgb(230, 234, 248),
    muted: Color::Rgb(156, 162, 186),
    selected_bg: Color::Rgb(42, 34, 62),
};

pub const ROSE_PINE: Palette = Palette {
    name: "rose-pine",
    bg: Color::Rgb(15, 13, 21),
    panel: Color::Rgb(23, 20, 32),
    border: Color::Rgb(56, 51, 72),
    accent: Color::Rgb(235, 134, 158),
    secondary: Color::Rgb(246, 193, 119),
    success: Color::Rgb(156, 207, 216),
    warning: Color::Rgb(234, 157, 52),
    error: Color::Rgb(235, 111, 146),
    text: Color::Rgb(234, 231, 246),
    muted: Color::Rgb(156, 150, 178),
    selected_bg: Color::Rgb(49, 31, 46),
};

pub const NORD_FROST: Palette = Palette {
    name: "nord-frost",
    bg: Color::Rgb(14, 17, 23),
    panel: Color::Rgb(22, 27, 36),
    border: Color::Rgb(50, 60, 77),
    accent: Color::Rgb(125, 211, 232),
    secondary: Color::Rgb(180, 142, 173),
    success: Color::Rgb(163, 190, 140),
    warning: Color::Rgb(235, 203, 139),
    error: Color::Rgb(224, 108, 117),
    text: Color::Rgb(232, 237, 244),
    muted: Color::Rgb(148, 161, 181),
    selected_bg: Color::Rgb(26, 42, 56),
};

pub const LIGHT: Palette = Palette {
    name: "light",
    bg: Color::Rgb(246, 244, 240),
    panel: Color::Rgb(236, 233, 227),
    border: Color::Rgb(206, 201, 193),
    accent: Color::Rgb(217, 83, 25),
    secondary: Color::Rgb(15, 118, 168),
    success: Color::Rgb(18, 135, 86),
    warning: Color::Rgb(176, 108, 12),
    error: Color::Rgb(204, 41, 61),
    text: Color::Rgb(26, 25, 24),
    muted: Color::Rgb(105, 101, 96),
    selected_bg: Color::Rgb(244, 226, 214),
};

/// All built-in themes in display order.
pub const BUILTIN_THEMES: &[Palette] = &[
    EMBER_NEON,
    EMERALD_CYBER,
    SYNTHWAVE,
    TOKYO_NIGHT,
    CATPPUCCIN_MOCHA,
    ROSE_PINE,
    NORD_FROST,
    LIGHT,
];

fn active_lock() -> &'static RwLock<Palette> {
    static ACTIVE: OnceLock<RwLock<Palette>> = OnceLock::new();
    ACTIVE.get_or_init(|| RwLock::new(EMBER_NEON))
}

/// Return the currently active theme palette.
pub fn current() -> Palette {
    active_lock().read().map(|g| *g).unwrap_or(EMBER_NEON)
}

/// Names of all built-in themes.
pub fn theme_names() -> Vec<&'static str> {
    BUILTIN_THEMES.iter().map(|p| p.name).collect()
}

/// Short palette subtitle for the `/theme` picker.
pub fn theme_description(name: &str) -> &'static str {
    match name {
        "ember-neon" => "obsidian · ember orange & sky",
        "emerald-cyber" => "obsidian · royal emerald & gold",
        "synthwave" => "midnight · electric rose & cyan",
        "tokyo-night" => "midnight · electric blue & violet",
        "catppuccin-mocha" => "espresso · mauve & sky",
        "rose-pine" => "velvet · luminous rose & gold",
        "nord-frost" => "polar night · glacier cyan & aurora",
        "light" => "warm alabaster · burnt ember & ink",
        _ => "",
    }
}

/// Switch the active theme by name (`dark` aliases `ember-neon`).
/// Returns `true` if the theme was found and applied.
pub fn set_theme(name: &str) -> bool {
    let needle = name.trim().to_ascii_lowercase();
    let target = if needle == "dark" {
        Some(EMBER_NEON)
    } else if needle == "emerald" {
        Some(EMERALD_CYBER)
    } else {
        BUILTIN_THEMES.iter().find(|p| p.name == needle).copied()
    };
    if let Some(pal) = target {
        if let Ok(mut guard) = active_lock().write() {
            *guard = pal;
        }
        true
    } else {
        false
    }
}

/// Base style: text on the active theme background.
pub fn base() -> Style {
    let p = current();
    Style::new().fg(p.text).bg(p.bg)
}

/// Plain text style.
pub fn text() -> Style {
    base()
}

/// Muted text style.
pub fn muted() -> Style {
    let p = current();
    Style::new().fg(p.muted).bg(p.bg)
}

/// Active accent style.
pub fn accent() -> Style {
    let p = current();
    Style::new().fg(p.accent).bg(p.bg)
}

/// Bold active accent style (titles, labels, wordmark).
pub fn accent_bold() -> Style {
    accent().add_modifier(Modifier::BOLD)
}

/// Secondary accent style (code, paths, subagent tags).
pub fn secondary() -> Style {
    let p = current();
    Style::new().fg(p.secondary).bg(p.bg)
}

/// Selection highlight style inside the prompt editor.
pub fn selected() -> Style {
    let p = current();
    Style::new().fg(p.text).bg(p.selected_bg)
}

/// Border/rule style.
pub fn border() -> Style {
    let p = current();
    Style::new().fg(p.border).bg(p.bg)
}

/// Success style.
pub fn success() -> Style {
    let p = current();
    Style::new().fg(p.success).bg(p.bg)
}

/// Warning style.
pub fn warning() -> Style {
    let p = current();
    Style::new().fg(p.warning).bg(p.bg)
}

/// Error style.
pub fn error() -> Style {
    let p = current();
    Style::new().fg(p.error).bg(p.bg)
}

/// Dim/italic style used for thinking blocks.
pub fn thinking() -> Style {
    let p = current();
    Style::new()
        .fg(p.muted)
        .bg(p.bg)
        .add_modifier(Modifier::ITALIC)
}

/// Panel surface style.
pub fn panel() -> Style {
    let p = current();
    Style::new().fg(p.text).bg(p.panel)
}

/// Compute a color for a hex RGB triple, clamped into the terminal palette.
pub const fn rgb(r: u8, g: u8, b: u8) -> Color {
    Color::Rgb(r, g, b)
}

/// Linear blend between two RGB triples, `t` clamped to `0.0..=1.0`.
pub fn blend(a: (u8, u8, u8), b: (u8, u8, u8), t: f64) -> Color {
    let t = t.clamp(0.0, 1.0);
    let mix = |x: u8, y: u8| -> u8 {
        let out = x as f64 + (y as f64 - x as f64) * t;
        out.round().clamp(0.0, 255.0) as u8
    };
    Color::Rgb(mix(a.0, b.0), mix(a.1, b.1), mix(a.2, b.2))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rel_luminance(c: Color) -> f64 {
        let Color::Rgb(r, g, b) = c else {
            panic!("expected RGB color, got {c:?}");
        };
        let chan = |v: u8| {
            let s = v as f64 / 255.0;
            if s <= 0.03928 {
                s / 12.92
            } else {
                ((s + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * chan(r) + 0.7152 * chan(g) + 0.0722 * chan(b)
    }

    fn contrast(a: Color, b: Color) -> f64 {
        let la = rel_luminance(a);
        let lb = rel_luminance(b);
        let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
        (hi + 0.05) / (lo + 0.05)
    }

    #[test]
    fn all_builtin_themes_have_high_contrast_and_distinct_roles() {
        for pal in BUILTIN_THEMES {
            let is_light = pal.name == "light";
            let bg_l = rel_luminance(pal.bg);
            if !is_light {
                assert!(
                    bg_l < 0.012,
                    "{}: dark theme bg should be deep obsidian (L={bg_l:.4})",
                    pal.name
                );
            } else {
                assert!(bg_l > 0.80, "light theme bg should be bright paper");
            }
            assert_ne!(pal.bg, pal.panel, "{}: panel must differ from bg", pal.name);
            assert_ne!(
                pal.accent, pal.secondary,
                "{}: accent and secondary must be distinct",
                pal.name
            );
            assert_ne!(
                pal.accent, pal.success,
                "{}: accent and success must be distinct",
                pal.name
            );
            assert_ne!(
                pal.secondary, pal.success,
                "{}: secondary and success must be distinct",
                pal.name
            );
            assert_ne!(
                pal.accent, pal.text,
                "{}: accent and text must be distinct",
                pal.name
            );
            assert!(
                contrast(pal.text, pal.bg) >= 12.0,
                "{}: text contrast too low ({:.2})",
                pal.name,
                contrast(pal.text, pal.bg)
            );
            assert!(
                contrast(pal.muted, pal.bg) >= 5.0,
                "{}: muted contrast too low ({:.2})",
                pal.name,
                contrast(pal.muted, pal.bg)
            );
            let min_accent = if is_light { 3.5 } else { 4.5 };
            assert!(
                contrast(pal.accent, pal.bg) >= min_accent,
                "{}: accent contrast too low ({:.2})",
                pal.name,
                contrast(pal.accent, pal.bg)
            );
            assert!(
                contrast(pal.error, pal.bg) >= 4.5,
                "{}: error contrast too low ({:.2})",
                pal.name,
                contrast(pal.error, pal.bg)
            );
            assert!(
                !theme_description(pal.name).is_empty(),
                "{}: missing theme description",
                pal.name
            );
        }
    }
}
