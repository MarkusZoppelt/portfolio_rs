//! The color theme setting.

use std::fmt::{Display, Formatter, Result};

use serde::{Deserialize, Serialize};

/// The color theme of a user interface.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum ThemeMode {
    /// Light text on a dark background.
    #[default]
    Dark,
    /// Dark text on a light background.
    Light,
}

impl Display for ThemeMode {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result {
        match self {
            ThemeMode::Dark => write!(f, "dark"),
            ThemeMode::Light => write!(f, "light"),
        }
    }
}

impl ThemeMode {
    /// Parses a theme name. Accepts `dark`, `d`, `light` and `l` in upper or
    /// lower case, and returns `None` for anything else.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_lowercase().as_str() {
            "dark" | "d" => Some(ThemeMode::Dark),
            "light" | "l" => Some(ThemeMode::Light),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_theme_mode_parse() {
        assert_eq!(ThemeMode::parse("dark"), Some(ThemeMode::Dark));
        assert_eq!(ThemeMode::parse("DARK"), Some(ThemeMode::Dark));
        assert_eq!(ThemeMode::parse("light"), Some(ThemeMode::Light));
        assert_eq!(ThemeMode::parse("invalid"), None);
        assert_eq!(ThemeMode::parse(" d "), Some(ThemeMode::Dark));
        assert_eq!(ThemeMode::parse("L"), Some(ThemeMode::Light));
    }

    #[test]
    fn test_theme_mode_display_roundtrips_through_parse() {
        for mode in [ThemeMode::Dark, ThemeMode::Light] {
            assert_eq!(ThemeMode::parse(&mode.to_string()), Some(mode));
        }
        assert_eq!(ThemeMode::Dark.to_string(), "dark");
        assert_eq!(ThemeMode::Light.to_string(), "light");
    }
}
