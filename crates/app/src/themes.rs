//! The themes in Preferences. Each has a light and a dark variant, and the
//! Appearance preference (or the system) picks between them, as in Zed.
//! TableMinus's own quiet, macOS-like colours come first; the others are
//! well-known editor palettes, with the SQL editor's syntax colours to
//! match.

/// Every colour the interface takes from a theme, as `0xRRGGBB`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Palette {
    pub background: u32,
    pub foreground: u32,
    pub muted_foreground: u32,
    pub border: u32,
    /// Input borders and the window's edge.
    pub input: u32,
    pub muted: u32,
    /// Hovered menu items.
    pub accent: u32,
    pub popover: u32,
    /// Title bar, sidebar, status bar, tab bar and grid headers.
    pub raised: u32,
    pub secondary: u32,
    pub secondary_hover: u32,
    pub secondary_active: u32,
    /// Icon buttons at rest.
    pub secondary_foreground: u32,
    pub sidebar_accent: u32,
    pub list_even: u32,
    pub list_hover: u32,
    pub table_even: u32,
    pub table_hover: u32,
    pub row_border: u32,
    pub segmented: u32,
    pub active_line: u32,
    pub line_number: u32,
    /// Focus, selection, links and primary buttons.
    pub blue: u32,
    pub red: u32,
    /// Inserted rows, pending changes; `None` keeps the library's own.
    pub green: Option<u32>,
    pub yellow: Option<u32>,
    pub syntax: Option<Syntax>,
}

/// The SQL editor's colours.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Syntax {
    pub keyword: u32,
    pub string: u32,
    pub number: u32,
    pub comment: u32,
    pub function: u32,
    pub type_: u32,
    pub constant: u32,
}

/// What a theme variant gives; the shades between are mixed from it.
struct Base {
    background: u32,
    foreground: u32,
    muted_foreground: u32,
    border: u32,
    raised: u32,
    blue: u32,
    red: u32,
    green: u32,
    yellow: u32,
    syntax: Syntax,
}

/// `a` moved `t` of the way to `b`.
pub fn mix(a: u32, b: u32, t: f32) -> u32 {
    let channel = |shift: u32| {
        let (x, y) = (((a >> shift) & 0xff) as f32, ((b >> shift) & 0xff) as f32);
        ((x + (y - x) * t).round() as u32).min(255) << shift
    };
    channel(16) | channel(8) | channel(0)
}

impl Base {
    fn palette(&self, dark: bool) -> Palette {
        let (bg, fg) = (self.background, self.foreground);
        // Steps from the background toward the text, for hover and the like.
        let step = |t: f32| mix(bg, fg, if dark { t } else { t * 0.8 });
        Palette {
            background: bg,
            foreground: fg,
            muted_foreground: self.muted_foreground,
            border: self.border,
            input: mix(self.border, fg, 0.12),
            muted: step(0.05),
            accent: step(0.09),
            popover: if dark { mix(bg, self.raised, 0.5) } else { bg },
            raised: self.raised,
            secondary: step(0.08),
            secondary_hover: step(0.12),
            secondary_active: step(0.16),
            secondary_foreground: mix(self.muted_foreground, fg, 0.3),
            sidebar_accent: mix(self.raised, fg, 0.1),
            list_even: step(0.02),
            list_hover: step(0.07),
            table_even: step(0.025),
            table_hover: step(0.06),
            row_border: step(0.04),
            segmented: mix(self.raised, fg, 0.07),
            active_line: step(0.03),
            line_number: mix(bg, self.muted_foreground, 0.7),
            blue: self.blue,
            red: self.red,
            green: Some(self.green),
            yellow: Some(self.yellow),
            syntax: Some(self.syntax),
        }
    }
}

/// A theme: its name in Preferences and its two variants.
pub struct Theme {
    pub name: &'static str,
    light: Variant,
    dark: Variant,
}

enum Variant {
    Full(Palette),
    Base(Base),
}

impl Theme {
    pub fn palette(&self, dark: bool) -> Palette {
        match if dark { &self.dark } else { &self.light } {
            Variant::Full(palette) => *palette,
            Variant::Base(base) => base.palette(dark),
        }
    }
}

/// The theme named `name`, or TableMinus's own.
pub fn find(name: &str) -> &'static Theme {
    THEMES.iter().find(|t| t.name == name).unwrap_or(&THEMES[0])
}

pub const DEFAULT: &str = "TableMinus";

pub static THEMES: [Theme; 7] = [
    Theme {
        name: DEFAULT,
        light: Variant::Full(Palette {
            background: 0xffffff,
            foreground: 0x1d1d1f,
            muted_foreground: 0x6e6e73,
            border: 0xe2e2e4,
            input: 0xd2d2d7,
            muted: 0xf2f2f4,
            accent: 0xebebed,
            popover: 0xffffff,
            raised: 0xf5f5f7,
            secondary: 0xf0f0f2,
            secondary_hover: 0xe8e8ea,
            secondary_active: 0xe0e0e2,
            secondary_foreground: 0x5e5e63,
            sidebar_accent: 0xe6e6e8,
            list_even: 0xfafafa,
            list_hover: 0xf0f0f2,
            table_even: 0xf7f7f9,
            table_hover: 0xf0f0f2,
            row_border: 0xf0f0f2,
            segmented: 0xe9e9eb,
            active_line: 0xf6f8fb,
            line_number: 0xb0b0b5,
            blue: 0x007aff,
            red: 0xff3b30,
            green: None,
            yellow: None,
            syntax: None,
        }),
        dark: Variant::Full(Palette {
            background: 0x1e1e1e,
            foreground: 0xe5e5e5,
            muted_foreground: 0x8e8e93,
            border: 0x323232,
            input: 0x3a3a3c,
            muted: 0x2a2a2a,
            accent: 0x2f2f31,
            popover: 0x2a2a2c,
            raised: 0x262626,
            secondary: 0x2f2f31,
            secondary_hover: 0x38383a,
            secondary_active: 0x404042,
            secondary_foreground: 0xa1a1a6,
            sidebar_accent: 0x333335,
            list_even: 0x222222,
            list_hover: 0x2c2c2e,
            table_even: 0x232323,
            table_hover: 0x29292b,
            row_border: 0x262626,
            segmented: 0x2c2c2e,
            active_line: 0x242426,
            line_number: 0x5a5a5e,
            blue: 0x0a84ff,
            red: 0xff453a,
            green: None,
            yellow: None,
            syntax: None,
        }),
    },
    Theme {
        name: "One",
        light: Variant::Base(Base {
            background: 0xfafafa,
            foreground: 0x383a42,
            muted_foreground: 0x696c77,
            border: 0xdbdbdc,
            raised: 0xf0f0f1,
            blue: 0x4078f2,
            red: 0xe45649,
            green: 0x50a14f,
            yellow: 0xc18401,
            syntax: Syntax {
                keyword: 0xa626a4,
                string: 0x50a14f,
                number: 0x986801,
                comment: 0xa0a1a7,
                function: 0x4078f2,
                type_: 0xc18401,
                constant: 0x986801,
            },
        }),
        dark: Variant::Base(Base {
            background: 0x282c34,
            foreground: 0xabb2bf,
            muted_foreground: 0x7f848e,
            border: 0x3b4048,
            raised: 0x21252b,
            blue: 0x61afef,
            red: 0xe06c75,
            green: 0x98c379,
            yellow: 0xe5c07b,
            syntax: Syntax {
                keyword: 0xc678dd,
                string: 0x98c379,
                number: 0xd19a66,
                comment: 0x5c6370,
                function: 0x61afef,
                type_: 0xe5c07b,
                constant: 0xd19a66,
            },
        }),
    },
    Theme {
        name: "GitHub",
        light: Variant::Base(Base {
            background: 0xffffff,
            foreground: 0x1f2328,
            muted_foreground: 0x59636e,
            border: 0xd1d9e0,
            raised: 0xf6f8fa,
            blue: 0x0969da,
            red: 0xcf222e,
            green: 0x1a7f37,
            yellow: 0x9a6700,
            syntax: Syntax {
                keyword: 0xcf222e,
                string: 0x0a3069,
                number: 0x0550ae,
                comment: 0x59636e,
                function: 0x8250df,
                type_: 0x953800,
                constant: 0x0550ae,
            },
        }),
        dark: Variant::Base(Base {
            background: 0x0d1117,
            foreground: 0xe6edf3,
            muted_foreground: 0x9198a1,
            border: 0x30363d,
            raised: 0x161b22,
            blue: 0x4493f8,
            red: 0xff7b72,
            green: 0x3fb950,
            yellow: 0xd29922,
            syntax: Syntax {
                keyword: 0xff7b72,
                string: 0xa5d6ff,
                number: 0x79c0ff,
                comment: 0x8b949e,
                function: 0xd2a8ff,
                type_: 0xffa657,
                constant: 0x79c0ff,
            },
        }),
    },
    Theme {
        name: "Solarized",
        light: Variant::Base(Base {
            background: 0xfdf6e3,
            foreground: 0x586e75,
            muted_foreground: 0x839496,
            border: 0xe4ddc8,
            raised: 0xeee8d5,
            blue: 0x268bd2,
            red: 0xdc322f,
            green: 0x859900,
            yellow: 0xb58900,
            syntax: Syntax {
                keyword: 0x859900,
                string: 0x2aa198,
                number: 0xd33682,
                comment: 0x93a1a1,
                function: 0x268bd2,
                type_: 0xb58900,
                constant: 0xcb4b16,
            },
        }),
        dark: Variant::Base(Base {
            background: 0x002b36,
            foreground: 0x93a1a1,
            muted_foreground: 0x657b83,
            border: 0x0d3a45,
            raised: 0x073642,
            blue: 0x268bd2,
            red: 0xdc322f,
            green: 0x859900,
            yellow: 0xb58900,
            syntax: Syntax {
                keyword: 0x859900,
                string: 0x2aa198,
                number: 0xd33682,
                comment: 0x586e75,
                function: 0x268bd2,
                type_: 0xb58900,
                constant: 0xcb4b16,
            },
        }),
    },
    Theme {
        name: "Gruvbox",
        light: Variant::Base(Base {
            background: 0xfbf1c7,
            foreground: 0x3c3836,
            muted_foreground: 0x7c6f64,
            border: 0xd5c4a1,
            raised: 0xf2e5bc,
            blue: 0x076678,
            red: 0x9d0006,
            green: 0x79740e,
            yellow: 0xb57614,
            syntax: Syntax {
                keyword: 0x9d0006,
                string: 0x79740e,
                number: 0x8f3f71,
                comment: 0x928374,
                function: 0x427b58,
                type_: 0xb57614,
                constant: 0x8f3f71,
            },
        }),
        dark: Variant::Base(Base {
            background: 0x282828,
            foreground: 0xebdbb2,
            muted_foreground: 0xa89984,
            border: 0x504945,
            raised: 0x32302f,
            blue: 0x83a598,
            red: 0xfb4934,
            green: 0xb8bb26,
            yellow: 0xfabd2f,
            syntax: Syntax {
                keyword: 0xfb4934,
                string: 0xb8bb26,
                number: 0xd3869b,
                comment: 0x928374,
                function: 0x8ec07c,
                type_: 0xfabd2f,
                constant: 0xd3869b,
            },
        }),
    },
    Theme {
        name: "Catppuccin",
        light: Variant::Base(Base {
            background: 0xeff1f5,
            foreground: 0x4c4f69,
            muted_foreground: 0x6c6f85,
            border: 0xccd0da,
            raised: 0xe6e9ef,
            blue: 0x1e66f5,
            red: 0xd20f39,
            green: 0x40a02b,
            yellow: 0xdf8e1d,
            syntax: Syntax {
                keyword: 0x8839ef,
                string: 0x40a02b,
                number: 0xfe640b,
                comment: 0x8c8fa1,
                function: 0x1e66f5,
                type_: 0xdf8e1d,
                constant: 0xfe640b,
            },
        }),
        dark: Variant::Base(Base {
            background: 0x1e1e2e,
            foreground: 0xcdd6f4,
            muted_foreground: 0xa6adc8,
            border: 0x313244,
            raised: 0x181825,
            blue: 0x89b4fa,
            red: 0xf38ba8,
            green: 0xa6e3a1,
            yellow: 0xf9e2af,
            syntax: Syntax {
                keyword: 0xcba6f7,
                string: 0xa6e3a1,
                number: 0xfab387,
                comment: 0x7f849c,
                function: 0x89b4fa,
                type_: 0xf9e2af,
                constant: 0xfab387,
            },
        }),
    },
    Theme {
        name: "Tokyo Night",
        light: Variant::Base(Base {
            background: 0xe1e2e7,
            foreground: 0x3760bf,
            muted_foreground: 0x6172b0,
            border: 0xc4c8da,
            raised: 0xd5d6db,
            blue: 0x2e7de9,
            red: 0xf52a65,
            green: 0x587539,
            yellow: 0x8c6c3e,
            syntax: Syntax {
                keyword: 0x9854f1,
                string: 0x587539,
                number: 0xb15c00,
                comment: 0x848cb5,
                function: 0x2e7de9,
                type_: 0x007197,
                constant: 0xb15c00,
            },
        }),
        dark: Variant::Base(Base {
            background: 0x1a1b26,
            foreground: 0xc0caf5,
            muted_foreground: 0x737aa2,
            border: 0x292e42,
            raised: 0x16161e,
            blue: 0x7aa2f7,
            red: 0xf7768e,
            green: 0x9ece6a,
            yellow: 0xe0af68,
            syntax: Syntax {
                keyword: 0xbb9af7,
                string: 0x9ece6a,
                number: 0xff9e64,
                comment: 0x565f89,
                function: 0x7aa2f7,
                type_: 0x2ac3de,
                constant: 0xff9e64,
            },
        }),
    },
];

#[cfg(test)]
mod tests {
    use super::{THEMES, find, mix};

    #[test]
    fn mixes_colours() {
        assert_eq!(mix(0x000000, 0xffffff, 0.5), 0x808080);
        assert_eq!(mix(0x102030, 0x102030, 0.7), 0x102030);
        assert_eq!(mix(0xff0000, 0x0000ff, 1.0), 0x0000ff);
    }

    #[test]
    fn unknown_names_fall_back_to_the_default() {
        assert_eq!(find("Gruvbox").name, "Gruvbox");
        assert_eq!(find("No such theme").name, "TableMinus");
    }

    #[test]
    fn every_theme_has_readable_text() {
        // Text stands apart from its background in every variant.
        let luminance = |c: u32| {
            let channel = |s: u32| ((c >> s) & 0xff) as f32 / 255.;
            0.2126 * channel(16) + 0.7152 * channel(8) + 0.0722 * channel(0)
        };
        for theme in &THEMES {
            for dark in [false, true] {
                let p = theme.palette(dark);
                let (bg, fg) = (luminance(p.background), luminance(p.foreground));
                assert_eq!(bg < fg, dark, "{} {dark}", theme.name);
                assert!((bg - fg).abs() > 0.35, "{} {dark}", theme.name);
            }
        }
    }
}
