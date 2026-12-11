//! The themes in Preferences → Appearance. Each has a light and a dark
//! variant; the light mode's theme and the dark mode's are picked apart,
//! and the Appearance preference (or the system) picks between them.
//! TableMinus's own quiet, macOS-like colours come first; the others are
//! well-known editor palettes, with the SQL editor's syntax colours to
//! match.
//!
//! A theme gives a few base colours ([`BASE`]). Every other colour of the
//! [`Palette`] is mixed from them unless something pins it: the theme's
//! own tuning, or the user in Preferences, whose changes win.

use std::{collections::BTreeMap, path::PathBuf};

/// Where a colour is used, as Preferences groups them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Area {
    Interface,
    Grid,
    Editor,
}

impl Area {
    pub const ALL: [Area; 3] = [Area::Interface, Area::Grid, Area::Editor];

    pub fn label(self) -> &'static str {
        match self {
            Area::Interface => "Interface",
            Area::Grid => "Data Grid",
            Area::Editor => "SQL Editor",
        }
    }
}

/// One colour of the palette, as Preferences lists it.
pub struct Role {
    /// Its field, and its name in theme files.
    pub key: &'static str,
    pub label: &'static str,
    pub area: Area,
}

macro_rules! palette {
    ($($area:ident { $($field:ident: $label:literal,)* })*) => {
        /// Every colour the interface takes from a theme, as `0xRRGGBB`.
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
        pub struct Palette {
            $($(pub $field: u32,)*)*
        }

        /// Every colour, in the order Preferences lists them.
        pub static ROLES: &[Role] = &[$($(Role { key: stringify!($field), label: $label, area: Area::$area },)*)*];

        impl Palette {
            pub fn get(&self, key: &str) -> Option<u32> {
                match key {
                    $($(stringify!($field) => Some(self.$field),)*)*
                    _ => None,
                }
            }
        }
    };
}

palette! {
    Interface {
        background: "Window background",
        text: "Text",
        secondary_text: "Secondary text",
        accent: "Accent",
        bars: "Toolbar, tabs and status bar",
        sidebar: "Sidebar background",
        sidebar_highlight: "Sidebar highlight",
        list_selection: "Selected item",
        list_hover: "Hovered item",
        list_stripe: "Alternate list row",
        border: "Separators",
        control: "Button background",
        control_hover: "Button hover",
        control_active: "Button pressed",
        control_border: "Control border",
        icon: "Icons",
        segmented: "Segmented control",
        muted: "Muted background",
        hover: "Menu hover",
        popover: "Menus and popovers",
        text_selection: "Text selection",
        danger: "Danger",
        success: "Success",
        warning: "Warning",
    }
    Grid {
        header: "Column header background",
        header_text: "Column header text",
        cell_text: "Cell text",
        null_text: "NULL and empty text",
        number_text: "Number text",
        row_stripe: "Alternate row",
        row_hover: "Hovered row",
        row_line: "Row lines",
        selection: "Selected row",
        selection_border: "Selected cell border",
        inserted: "New rows",
        modified: "Changed cells",
        deleted: "Deleted rows",
    }
    Editor {
        editor_background: "Background",
        editor_text: "Text",
        current_line: "Current line",
        line_number: "Line numbers",
        keyword: "Keywords",
        string: "Strings",
        number: "Numbers",
        comment: "Comments",
        function: "Functions",
        types: "Types",
        constant: "Constants and booleans",
    }
}

/// The colours every theme gives; the rest are mixed from them.
pub const BASE: [&str; 16] = [
    "background",
    "text",
    "secondary_text",
    "border",
    "bars",
    "accent",
    "danger",
    "success",
    "warning",
    "keyword",
    "string",
    "number",
    "comment",
    "function",
    "types",
    "constant",
];

/// The base colours the greys are mixed from: a change to one of them
/// leaves a theme's tuned greys behind, which suited the old ones.
const GREYS_FROM: [&str; 5] = ["background", "text", "secondary_text", "border", "bars"];

/// Colours pinned, by key.
pub type Pins = BTreeMap<String, u32>;

impl Palette {
    /// Every colour: as `pins` give it, else mixed from the base colours.
    /// A base colour they lack is `fallback`'s.
    pub fn resolve(pins: &Pins, dark: bool, fallback: &Pins) -> Palette {
        let pin = |key: &str| pins.get(key).copied();
        let base = |key: &str| pin(key).or_else(|| fallback.get(key).copied()).unwrap_or(0);
        let or = |key: &str, mixed: u32| pin(key).unwrap_or(mixed);
        let (bg, text, secondary_text, border, bars) =
            (base("background"), base("text"), base("secondary_text"), base("border"), base("bars"));
        let (accent, warning, danger) = (base("accent"), base("warning"), base("danger"));
        // Steps from the background toward the text, for hover and the like.
        let step = |t: f32| mix(bg, text, if dark { t } else { t * 0.8 });
        let toward_accent = |light: f32, dark_: f32| mix(bg, accent, if dark { dark_ } else { light });
        let sidebar = or("sidebar", bars);
        let cell_text = or("cell_text", text);
        let editor_background = or("editor_background", bg);
        let editor_text = or("editor_text", text);
        Palette {
            background: bg,
            text,
            secondary_text,
            accent,
            bars,
            sidebar,
            sidebar_highlight: or("sidebar_highlight", mix(sidebar, text, 0.1)),
            // Lists are mostly in the sidebar: picked items tint it.
            list_selection: or("list_selection", mix(sidebar, accent, if dark { 0.3 } else { 0.14 })),
            list_hover: or("list_hover", step(0.07)),
            list_stripe: or("list_stripe", step(0.02)),
            border,
            control: or("control", step(0.08)),
            control_hover: or("control_hover", step(0.12)),
            control_active: or("control_active", step(0.16)),
            control_border: or("control_border", mix(border, text, 0.12)),
            icon: or("icon", mix(secondary_text, text, 0.3)),
            segmented: or("segmented", mix(bars, text, 0.07)),
            muted: or("muted", step(0.05)),
            hover: or("hover", step(0.09)),
            popover: or("popover", if dark { mix(bg, bars, 0.5) } else { bg }),
            text_selection: or("text_selection", toward_accent(0.25, 0.4)),
            danger,
            success: base("success"),
            warning,
            header: or("header", bars),
            header_text: or("header_text", secondary_text),
            cell_text,
            null_text: or("null_text", secondary_text),
            number_text: or("number_text", cell_text),
            row_stripe: or("row_stripe", step(0.025)),
            row_hover: or("row_hover", step(0.06)),
            row_line: or("row_line", step(0.04)),
            selection: or("selection", toward_accent(0.16, 0.32)),
            selection_border: or("selection_border", accent),
            inserted: or("inserted", warning),
            modified: or("modified", warning),
            deleted: or("deleted", danger),
            editor_background,
            editor_text,
            current_line: or("current_line", mix(editor_background, editor_text, if dark { 0.03 } else { 0.024 })),
            line_number: or("line_number", mix(editor_background, secondary_text, 0.7)),
            keyword: base("keyword"),
            string: base("string"),
            number: base("number"),
            comment: base("comment"),
            function: base("function"),
            types: base("types"),
            constant: base("constant"),
        }
    }

    /// Every colour, by key, as a theme file holds them.
    #[cfg(test)]
    pub fn pins(&self) -> Pins {
        ROLES.iter().filter_map(|role| Some((role.key.to_string(), self.get(role.key)?))).collect()
    }
}

/// `a` moved `t` of the way to `b`.
pub fn mix(a: u32, b: u32, t: f32) -> u32 {
    let channel = |shift: u32| {
        let (x, y) = (((a >> shift) & 0xff) as f32, ((b >> shift) & 0xff) as f32);
        ((x + (y - x) * t).round() as u32).min(255) << shift
    };
    channel(16) | channel(8) | channel(0)
}

/// `#rrggbb`.
pub fn hex(color: u32) -> String {
    format!("#{color:06x}")
}

/// A colour as typed: `#rrggbb`, `rrggbb` or `#rgb`.
pub fn parse_hex(text: &str) -> Option<u32> {
    let digits = text.trim().trim_start_matches('#');
    let full = match digits.len() {
        3 => digits.chars().flat_map(|c| [c, c]).collect(),
        6 => digits.to_string(),
        _ => return None,
    };
    u32::from_str_radix(&full, 16).ok()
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

/// What a built-in theme variant gives; the shades between are mixed from
/// it.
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

impl Base {
    fn pins(&self) -> Pins {
        let s = &self.syntax;
        [
            ("background", self.background),
            ("text", self.foreground),
            ("secondary_text", self.muted_foreground),
            ("border", self.border),
            ("bars", self.raised),
            ("accent", self.blue),
            ("danger", self.red),
            ("success", self.green),
            ("warning", self.yellow),
            ("keyword", s.keyword),
            ("string", s.string),
            ("number", s.number),
            ("comment", s.comment),
            ("function", s.function),
            ("types", s.type_),
            ("constant", s.constant),
        ]
        .into_iter()
        .map(|(key, color)| (key.to_string(), color))
        .collect()
    }
}

/// A built-in theme: its name in Preferences and its two variants.
pub struct Theme {
    pub name: &'static str,
    light: Variant,
    dark: Variant,
}

enum Variant {
    Base(Base),
    /// With some of the mixed colours tuned by hand.
    Tuned(Base, &'static [(&'static str, u32)]),
}

impl Variant {
    fn pins(&self) -> Pins {
        match self {
            Variant::Base(base) => base.pins(),
            Variant::Tuned(base, tuned) => {
                let mut pins = base.pins();
                pins.extend(tuned.iter().map(|(key, color)| (key.to_string(), *color)));
                pins
            }
        }
    }
}

/// A theme as Preferences offers it: built in, or read from a file in the
/// themes folder. A file may give one variant only.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub name: String,
    pub light: Option<Pins>,
    pub dark: Option<Pins>,
    /// The file it was read from; `None` when built in.
    pub file: Option<PathBuf>,
}

impl Entry {
    pub fn variant(&self, dark: bool) -> Option<&Pins> {
        if dark { self.dark.as_ref() } else { self.light.as_ref() }
    }

    /// Its colours in `dark` or light mode, without the user's changes.
    pub fn palette(&self, dark: bool) -> Option<Palette> {
        Some(Palette::resolve(self.variant(dark)?, dark, &fallback(dark)))
    }
}

/// The built-in themes, TableMinus's first.
pub fn builtin() -> Vec<Entry> {
    THEMES
        .iter()
        .map(|theme| Entry {
            name: theme.name.to_string(),
            light: Some(theme.light.pins()),
            dark: Some(theme.dark.pins()),
            file: None,
        })
        .collect()
}

/// TableMinus's colours, for whatever a theme file leaves out.
fn fallback(dark: bool) -> Pins {
    let theme = &THEMES[0];
    if dark { theme.dark.pins() } else { theme.light.pins() }
}

/// Where the user's changes to a theme variant are kept in the settings.
pub fn changes_key(name: &str, dark: bool) -> String {
    format!("{name}/{}", if dark { "dark" } else { "light" })
}

/// The colours to use: theme `name`'s in `dark` or light mode (else
/// TableMinus's), with the user's `changes` (`#rrggbb` by key) over them.
pub fn palette(themes: &[Entry], name: &str, dark: bool, changes: Option<&BTreeMap<String, String>>) -> Palette {
    let entry = themes
        .iter()
        .find(|t| t.name == name && t.variant(dark).is_some())
        .or_else(|| themes.iter().find(|t| t.variant(dark).is_some()));
    let mut pins = entry.and_then(|t| t.variant(dark)).cloned().unwrap_or_else(|| fallback(dark));
    let changes: Pins = changes
        .into_iter()
        .flatten()
        .filter(|(key, _)| ROLES.iter().any(|r| r.key == key.as_str()))
        .filter_map(|(key, color)| Some((key.clone(), parse_hex(color)?)))
        .collect();
    // New greys leave the theme's tuning of the old ones behind.
    if changes.keys().any(|key| GREYS_FROM.contains(&key.as_str())) {
        pins.retain(|key, _| BASE.contains(&key.as_str()));
    }
    pins.extend(changes);
    Palette::resolve(&pins, dark, &fallback(dark))
}

pub const DEFAULT: &str = "TableMinus";

pub static THEMES: [Theme; 7] = [
    Theme {
        name: DEFAULT,
        light: Variant::Tuned(
            Base {
                background: 0xffffff,
                foreground: 0x1d1d1f,
                muted_foreground: 0x6e6e73,
                border: 0xe2e2e4,
                raised: 0xf5f5f7,
                blue: 0x007aff,
                red: 0xff3b30,
                green: 0x22c55e,
                yellow: 0xeab308,
                // Xcode's, as the component library has them.
                syntax: Syntax {
                    keyword: 0x0433ff,
                    string: 0x036a07,
                    number: 0x0433ff,
                    comment: 0x007fff,
                    function: 0x0000a2,
                    type_: 0x6f42c1,
                    constant: 0xc5060b,
                },
            },
            &[
                ("control_border", 0xd2d2d7),
                ("muted", 0xf2f2f4),
                ("hover", 0xebebed),
                ("popover", 0xffffff),
                ("control", 0xf0f0f2),
                ("control_hover", 0xe8e8ea),
                ("control_active", 0xe0e0e2),
                ("icon", 0x5e5e63),
                ("sidebar_highlight", 0xe6e6e8),
                ("list_stripe", 0xfafafa),
                ("list_hover", 0xf0f0f2),
                ("row_stripe", 0xf7f7f9),
                ("row_hover", 0xf0f0f2),
                ("row_line", 0xf0f0f2),
                ("segmented", 0xe9e9eb),
                ("current_line", 0xf6f8fb),
                ("line_number", 0xb0b0b5),
            ],
        ),
        dark: Variant::Tuned(
            Base {
                background: 0x1e1e1e,
                foreground: 0xe5e5e5,
                muted_foreground: 0x8e8e93,
                border: 0x323232,
                raised: 0x262626,
                blue: 0x0a84ff,
                red: 0xff453a,
                green: 0x4ade80,
                yellow: 0xfacc15,
                syntax: Syntax {
                    keyword: 0x87b1f6,
                    string: 0xa3e09f,
                    number: 0xcc9e00,
                    comment: 0x9d9d9d,
                    function: 0xb3c5f3,
                    type_: 0xcba6f7,
                    constant: 0xcc9e00,
                },
            },
            &[
                ("control_border", 0x3a3a3c),
                ("muted", 0x2a2a2a),
                ("hover", 0x2f2f31),
                ("popover", 0x2a2a2c),
                ("control", 0x2f2f31),
                ("control_hover", 0x38383a),
                ("control_active", 0x404042),
                ("icon", 0xa1a1a6),
                ("sidebar_highlight", 0x333335),
                ("list_stripe", 0x222222),
                ("list_hover", 0x2c2c2e),
                ("row_stripe", 0x232323),
                ("row_hover", 0x29292b),
                ("row_line", 0x262626),
                ("segmented", 0x2c2c2e),
                ("current_line", 0x242426),
                ("line_number", 0x5a5a5e),
            ],
        ),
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
    use std::collections::BTreeMap;

    use super::{BASE, Palette, ROLES, THEMES, builtin, changes_key, hex, mix, palette, parse_hex};

    #[test]
    fn mixes_colours() {
        assert_eq!(mix(0x000000, 0xffffff, 0.5), 0x808080);
        assert_eq!(mix(0x102030, 0x102030, 0.7), 0x102030);
        assert_eq!(mix(0xff0000, 0x0000ff, 1.0), 0x0000ff);
    }

    #[test]
    fn reads_and_writes_hex() {
        assert_eq!(parse_hex("#1A2b3c"), Some(0x1a2b3c));
        assert_eq!(parse_hex(" 1a2b3c "), Some(0x1a2b3c));
        assert_eq!(parse_hex("#abc"), Some(0xaabbcc));
        for wrong in ["", "#12345", "#gggggg", "#1234567"] {
            assert_eq!(parse_hex(wrong), None, "{wrong}");
        }
        assert_eq!(hex(0x00ff0a), "#00ff0a");
    }

    #[test]
    fn unknown_names_fall_back_to_the_default() {
        let themes = builtin();
        let gruvbox = themes.iter().find(|t| t.name == "Gruvbox").unwrap().palette(true).unwrap();
        assert_eq!(palette(&themes, "Gruvbox", true, None), gruvbox);
        assert_eq!(palette(&themes, "No such theme", false, None), themes[0].palette(false).unwrap());
    }

    #[test]
    fn every_colour_has_a_role_and_every_theme_its_base() {
        let keys: Vec<&str> = ROLES.iter().map(|r| r.key).collect();
        assert!(BASE.iter().all(|key| keys.contains(key)));
        for theme in builtin() {
            for dark in [false, true] {
                let pins = theme.variant(dark).unwrap();
                assert!(BASE.iter().all(|key| pins.contains_key(*key)), "{} {dark}", theme.name);
                assert!(pins.keys().all(|key| keys.contains(&key.as_str())), "{} {dark}", theme.name);
            }
        }
    }

    #[test]
    fn changes_pin_colours_and_what_is_mixed_follows() {
        let themes = builtin();
        let mut changes = BTreeMap::new();
        changes.insert("accent".to_string(), "#ff0000".to_string());
        let changed = palette(&themes, "TableMinus", false, Some(&changes));
        let plain = themes[0].palette(false).unwrap();
        assert_eq!((changed.accent, changed.selection_border), (0xff0000, 0xff0000), "the border follows");
        assert_eq!(changed.row_stripe, plain.row_stripe, "the tuned greys stay");
        // A new background leaves the tuning behind: the greys follow it.
        changes.insert("background".to_string(), "#000000".to_string());
        let changed = palette(&themes, "TableMinus", false, Some(&changes));
        assert_ne!(changed.row_stripe, plain.row_stripe);
        assert_eq!(changed.editor_background, 0x000000);
        // Unknown keys and bad colours are passed over.
        changes.insert("nonsense".to_string(), "#123456".to_string());
        changes.insert("text".to_string(), "blue".to_string());
        assert_eq!(palette(&themes, "TableMinus", false, Some(&changes)).text, plain.text);
        assert_eq!(changes_key("One", true), "One/dark");
    }

    #[test]
    fn the_palette_round_trips_through_pins() {
        for dark in [false, true] {
            let p = builtin()[2].palette(dark).unwrap();
            assert_eq!(Palette::resolve(&p.pins(), dark, &BTreeMap::new()), p);
        }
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
                let p = builtin().into_iter().find(|t| t.name == theme.name).unwrap().palette(dark).unwrap();
                let (bg, fg) = (luminance(p.background), luminance(p.text));
                assert_eq!(bg < fg, dark, "{} {dark}", theme.name);
                assert!((bg - fg).abs() > 0.35, "{} {dark}", theme.name);
            }
        }
    }
}
