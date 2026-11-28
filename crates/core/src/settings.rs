//! Holo file manager settings, persisted as plain `set <key> <value>` lines.

use crate::model::{SortBy, ViewMode};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Accent {
    Blue,
    Purple,
    Green,
    Orange,
}

impl Accent {
    pub const ALL: [Accent; 4] = [Accent::Blue, Accent::Purple, Accent::Green, Accent::Orange];

    pub fn rgb(self) -> u32 {
        match self {
            Accent::Blue => 0x33B5E5,
            Accent::Purple => 0xAA66CC,
            Accent::Green => 0x99CC00,
            Accent::Orange => 0xFFBB33,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Accent::Blue => "Holo blue",
            Accent::Purple => "Purple",
            Accent::Green => "Green",
            Accent::Orange => "Orange",
        }
    }

    pub fn word(self) -> &'static str {
        match self {
            Accent::Blue => "blue",
            Accent::Purple => "purple",
            Accent::Green => "green",
            Accent::Orange => "orange",
        }
    }

    pub fn next(self) -> Accent {
        match self {
            Accent::Blue => Accent::Purple,
            Accent::Purple => Accent::Green,
            Accent::Green => Accent::Orange,
            Accent::Orange => Accent::Blue,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Speed {
    Quick,
    Smooth,
    Off,
}

impl Speed {
    pub fn factor(self) -> f32 {
        match self {
            Speed::Quick => 1.0,
            Speed::Smooth => 1.6,
            Speed::Off => 0.0,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Speed::Quick => "Quick",
            Speed::Smooth => "Smooth",
            Speed::Off => "Off",
        }
    }

    pub fn next(self) -> Speed {
        match self {
            Speed::Quick => Speed::Smooth,
            Speed::Smooth => Speed::Off,
            Speed::Off => Speed::Quick,
        }
    }

    pub fn word(self) -> &'static str {
        match self {
            Speed::Quick => "quick",
            Speed::Smooth => "smooth",
            Speed::Off => "off",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Settings {
    pub accent: Accent,
    pub show_hidden: bool,
    pub thumbnails: bool,
    pub glow: bool,
    pub animations: Speed,
    pub view: ViewMode,
    pub sort: SortBy,
    pub sort_desc: bool,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            accent: Accent::Blue,
            show_hidden: false,
            thumbnails: true,
            glow: true,
            animations: Speed::Quick,
            view: ViewMode::List,
            sort: SortBy::Name,
            sort_desc: false,
        }
    }
}

fn on_off(b: bool) -> &'static str {
    if b { "on" } else { "off" }
}

fn parse_on_off(v: &str) -> Option<bool> {
    match v {
        "on" => Some(true),
        "off" => Some(false),
        _ => None,
    }
}

impl Settings {
    pub fn to_text(&self) -> String {
        let view = match self.view {
            ViewMode::List => "list",
            ViewMode::Grid => "grid",
        };
        let sort = match self.sort {
            SortBy::Name => "name",
            SortBy::Date => "date",
            SortBy::Size => "size",
            SortBy::Type => "type",
        };
        format!(
            "set accent {}\nset show_hidden {}\nset thumbnails {}\nset glow {}\nset animations {}\nset view {}\nset sort {}\nset sort_desc {}\n",
            self.accent.word(),
            on_off(self.show_hidden),
            on_off(self.thumbnails),
            on_off(self.glow),
            self.animations.word(),
            view,
            sort,
            on_off(self.sort_desc),
        )
    }

    pub fn from_text(s: &str) -> Settings {
        let mut out = Settings::default();
        for line in s.lines() {
            let mut parts = line.split_whitespace();
            let (Some("set"), Some(k), Some(v), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else { continue };
            match k {
                "accent" => {
                    if let Some(a) = Accent::ALL.into_iter().find(|a| a.word() == v) {
                        out.accent = a;
                    }
                }
                "show_hidden" => out.show_hidden = parse_on_off(v).unwrap_or(out.show_hidden),
                "thumbnails" => out.thumbnails = parse_on_off(v).unwrap_or(out.thumbnails),
                "glow" => out.glow = parse_on_off(v).unwrap_or(out.glow),
                "animations" => {
                    if let Some(sp) = [Speed::Quick, Speed::Smooth, Speed::Off].into_iter().find(|sp| sp.word() == v) {
                        out.animations = sp;
                    }
                }
                "view" => match v {
                    "list" => out.view = ViewMode::List,
                    "grid" => out.view = ViewMode::Grid,
                    _ => {}
                },
                "sort" => match v {
                    "name" => out.sort = SortBy::Name,
                    "date" => out.sort = SortBy::Date,
                    "size" => out.sort = SortBy::Size,
                    "type" => out.sort = SortBy::Type,
                    _ => {}
                },
                "sort_desc" => out.sort_desc = parse_on_off(v).unwrap_or(out.sort_desc),
                _ => {}
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_settings() {
        let s = Settings {
            accent: Accent::Green,
            show_hidden: true,
            thumbnails: false,
            glow: false,
            animations: Speed::Smooth,
            view: ViewMode::Grid,
            sort: SortBy::Size,
            sort_desc: true,
        };
        assert_eq!(Settings::from_text(&s.to_text()), s);
    }
}
