// LeanUI.Kit ("OrbKit") canonical token alignment (`ui/tokens.json` exported from Th0rgal/lean-ui).
// Aligns Flea's frosted sidebar alpha (78% 0xC7 dark / 86% 0xDB light), Operational Dark/Light
// palettes (#141414 / #FFFFFF canvas, #121313 / #F6F6F4 sidebar, #2C2C2C / #E0DFD9 borders),
// and font triad (`IBM Plex Sans` UI chrome + `Lilex` with `tnum` metrics/columns).

use super::{Color, Theme};
use crate::jsondoc::{self, Json};

pub const TOKENS_JSON: &str = include_str!("../../ui/tokens.json");

#[derive(Clone, Debug, PartialEq)]
pub struct OrbKitPreset {
    pub canvas: Color,
    pub sidebar_tint: Color,
    pub sidebar_alpha_byte: u8,
    pub sidebar_alpha: f64,
    pub surface: Color,
    pub elevated_surface: Color,
    pub border: Color,
    pub text_strong: Color,
    pub text_primary: Color,
    pub text_secondary: Color,
    pub text_muted: Color,
    pub row_active: Color,
    pub accent: Color,
    pub success: Color,
    pub warning: Color,
    pub danger: Color,
}

#[derive(Clone, Debug, PartialEq)]
pub struct OrbKitTokens {
    pub schema_version: u32,
    pub ui_sans: String,
    pub editorial_serif: String,
    pub metrics_mono: String,
    pub mono_opentype_features: String,
    pub sidebar_default_px: u32,
    pub topbar_height_px: u32,
    pub row_height_px: u32,
    pub row_radius_frosted_px: u32,
    pub dark: OrbKitPreset,
    pub light: OrbKitPreset,
}

fn req_str<'a>(obj: &'a Json, key: &str) -> &'a str {
    obj.get(key)
        .and_then(Json::as_str)
        .unwrap_or_else(|| panic!("missing string token {key}"))
}

fn req_u32(obj: &Json, key: &str) -> u32 {
    obj.get(key)
        .and_then(Json::as_f64)
        .unwrap_or_else(|| panic!("missing numeric token {key}")) as u32
}

fn req_color(obj: &Json, key: &str) -> Color {
    let raw = req_str(obj, key);
    let hex6 = if raw.len() == 9 && raw.starts_with('#') {
        &raw[..7]
    } else {
        raw
    };
    Color::parse(hex6).unwrap_or_else(|| panic!("invalid hex color {key}={raw}"))
}

fn parse_preset(obj: &Json) -> OrbKitPreset {
    let alpha_byte = req_u32(obj, "sidebarAlphaByte") as u8;
    OrbKitPreset {
        canvas: req_color(obj, "canvas"),
        sidebar_tint: req_color(obj, "sidebar"),
        sidebar_alpha_byte: alpha_byte,
        sidebar_alpha: (alpha_byte as f64) / 255.0,
        surface: req_color(obj, "surface"),
        elevated_surface: req_color(obj, "elevatedSurface"),
        border: req_color(obj, "border"),
        text_strong: req_color(obj, "textStrong"),
        text_primary: req_color(obj, "textPrimary"),
        text_secondary: req_color(obj, "textSecondary"),
        text_muted: req_color(obj, "textMuted"),
        row_active: req_color(obj, "rowActive"),
        accent: req_color(obj, "accent"),
        success: req_color(obj, "success"),
        warning: req_color(obj, "warning"),
        danger: req_color(obj, "danger"),
    }
}

impl OrbKitTokens {
    pub fn load() -> Self {
        let doc = jsondoc::parse(TOKENS_JSON).expect("valid ui/tokens.json");
        let fonts = doc.get("fonts").expect("fonts section");
        let geom = doc.get("geometry").expect("geometry section");
        let op = doc
            .get("presets")
            .and_then(|p| p.get("operational"))
            .expect("operational preset");
        Self {
            schema_version: req_u32(&doc, "schemaVersion"),
            ui_sans: req_str(fonts, "uiSans").to_owned(),
            editorial_serif: req_str(fonts, "editorialSerif").to_owned(),
            metrics_mono: req_str(fonts, "metricsMono").to_owned(),
            mono_opentype_features: req_str(fonts, "monoOpenTypeFeatures").to_owned(),
            sidebar_default_px: req_u32(geom, "sidebarDefaultPx"),
            topbar_height_px: req_u32(geom, "topbarHeightPx"),
            row_height_px: req_u32(geom, "rowHeightPx"),
            row_radius_frosted_px: req_u32(geom, "rowRadiusFrostedPx"),
            dark: parse_preset(op.get("dark").expect("operational.dark")),
            light: parse_preset(op.get("light").expect("operational.light")),
        }
    }

    pub fn resolve_theme(&self, dark: bool, stop: Option<u32>) -> Theme {
        let p = if dark { &self.dark } else { &self.light };
        let colors_toml = format!(
            "background = \"{}\"\ndark_background = \"{}\"\nselection = \"{}\"\n\
             foreground = \"{}\"\nbright_foreground = \"{}\"\nmuted = \"{}\"\n\
             accent = \"{}\"\nred = \"{}\"\norange = \"{}\"\nyellow = \"{}\"\n\
             green = \"{}\"\ncyan = \"{}\"\nblue = \"{}\"\nmagenta = \"{}\"\n\
             dark_foreground = \"{}\"\n",
            p.canvas.hex(),
            p.surface.hex(),
            p.row_active.hex(),
            p.text_primary.hex(),
            p.text_strong.hex(),
            p.text_muted.hex(),
            p.accent.hex(),
            p.danger.hex(),
            p.warning.hex(),
            p.warning.hex(),
            p.success.hex(),
            p.accent.hex(),
            p.accent.hex(),
            p.danger.hex(),
            p.text_muted.hex(),
        );
        let shell_toml = format!(
            "[flea]\nbackground-alpha = \"{:.6}\"\n[font]\nbase-size = 13\n",
            p.sidebar_alpha
        );
        Theme::resolve(&colors_toml, &shell_toml, "", stop, &self.metrics_mono)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::ratio;

    #[test]
    fn orb_kit_tokens_match_ui_style_contract_in_dark_and_light() {
        let kit = OrbKitTokens::load();
        assert_eq!(kit.schema_version, 2);
        assert_eq!(kit.ui_sans, "IBM Plex Sans");
        assert_eq!(kit.editorial_serif, "Michelangelus");
        assert_eq!(kit.metrics_mono, "Lilex");
        assert!(kit.mono_opentype_features.contains("tnum"));
        assert_eq!(kit.sidebar_default_px, 220);
        assert_eq!(kit.topbar_height_px, 35);
        assert_eq!(kit.row_height_px, 30);
        assert_eq!(kit.row_radius_frosted_px, 9);

        // Dark Operational: #141414 canvas, #121313 @ 78% (199/255 = 0xC7) frosted sidebar, #2C2C2C border
        assert_eq!(kit.dark.canvas.hex(), "#141414");
        assert_eq!(kit.dark.sidebar_tint.hex(), "#121313");
        assert_eq!(kit.dark.sidebar_alpha_byte, 199);
        assert_eq!(kit.dark.border.hex(), "#2c2c2c");

        // Light Operational: #FFFFFF canvas, #F6F6F4 @ 86% (219/255 = 0xDB) frosted sidebar, #E0DFD9 border
        assert_eq!(kit.light.canvas.hex(), "#ffffff");
        assert_eq!(kit.light.sidebar_tint.hex(), "#f6f6f4");
        assert_eq!(kit.light.sidebar_alpha_byte, 219);
        assert_eq!(kit.light.border.hex(), "#e0dfd9");

        let dark_theme = kit.resolve_theme(true, None);
        let light_theme = kit.resolve_theme(false, None);
        assert_eq!(dark_theme.font.resolved_family, "Lilex");
        assert!(ratio(dark_theme.colors.foreground, dark_theme.colors.background) >= 4.5);
        assert!(ratio(light_theme.colors.foreground, light_theme.colors.background) >= 4.5);
    }
}
