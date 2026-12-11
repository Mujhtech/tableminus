//! The themes in Preferences → Appearance. Each has a light and a dark
//! variant; the light mode's theme and the dark mode's are picked apart,
//! and the Appearance preference (or the system) picks between them.
//! TableMinus's own quiet, macOS-like colours come first, then Arcade, its
//! own bolder one (charcoal, crimson, lime and electric blue); the others
//! are well-known editor palettes, with the SQL editor's syntax colours to
//! match.
//!
//! A theme gives a few base colours ([`BASE`]). Every other colour of the
//! [`Palette`] is mixed from them unless something pins it: the theme's
//! own tuning, or the user in Preferences, whose changes win.
//!
//! The user's own themes are JSON files in the themes folder:
//!
//! ```json
//! { "name": "Harbour", "light": { "background": "#ffffff", "accent": "#0a84ff" },
//!   "dark": { "background": "#1c1c1e", "accent": "#0a84ff" } }
//! ```
//!
//! Either mode may be left out, and any colour: what a file lacks is mixed
//! from what it gives, or else TableMinus's.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use anyhow::Context as _;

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

/// Colours mixed from no grey, which a theme keeps when the greys change.
const NOT_GREY: [&str; 5] = ["number_text", "selection_border", "inserted", "modified", "deleted"];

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

/// A see-through colour that looks like `color` over `background`: the
/// most transparent one (so what's under it shows the most), its opacity
/// at most `max_alpha`.
pub fn see_through(color: u32, background: u32, max_alpha: f32) -> (u32, f32) {
    let channels = |c: u32| [16, 8, 0].map(|shift| ((c >> shift) & 0xff) as f32);
    let (wanted, under) = (channels(color), channels(background));
    // Each channel can only reach the wanted value from the background at
    // an opacity of at least this much, with the colour at 0 or 255.
    let alpha = wanted
        .iter()
        .zip(&under)
        .map(|(&w, &b)| match w.total_cmp(&b) {
            std::cmp::Ordering::Greater => (w - b) / (255. - b),
            std::cmp::Ordering::Less => (b - w) / b,
            std::cmp::Ordering::Equal => 0.,
        })
        .fold(0., f32::max)
        .min(max_alpha);
    if alpha <= 0. {
        return (color, 0.);
    }
    let tint = wanted
        .iter()
        .zip(&under)
        .zip([16, 8, 0])
        .map(|((&w, &b), shift)| ((b + (w - b) / alpha).round().clamp(0., 255.) as u32) << shift)
        .fold(0, |c, channel| c | channel);
    (tint, alpha)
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
        pins.retain(|key, _| BASE.contains(&key.as_str()) || NOT_GREY.contains(&key.as_str()));
    }
    pins.extend(changes);
    Palette::resolve(&pins, dark, &fallback(dark))
}

pub const DEFAULT: &str = "TableMinus";

/// The folder of the user's themes, in TableMinus's own.
pub const FOLDER: &str = "themes";

/// A theme file as written.
#[derive(serde::Deserialize)]
struct File {
    #[serde(default)]
    name: String,
    light: Option<BTreeMap<String, String>>,
    dark: Option<BTreeMap<String, String>>,
}

/// Read a theme file. A colour by a name TableMinus doesn't know is passed
/// over (from a later version, say); a colour it can't read is an error.
pub fn read(path: &Path) -> anyhow::Result<Entry> {
    let text = std::fs::read_to_string(path).with_context(|| format!("Could not read {}", path.display()))?;
    let mut entry = parse(&text)?;
    if entry.name.is_empty() {
        entry.name = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    }
    entry.file = Some(path.to_path_buf());
    Ok(entry)
}

fn parse(text: &str) -> anyhow::Result<Entry> {
    let file: File = serde_json::from_str(text).context("Not a theme file")?;
    let variant = |colors: Option<BTreeMap<String, String>>, mode: &str| -> anyhow::Result<Option<Pins>> {
        let Some(colors) = colors else { return Ok(None) };
        let mut pins = Pins::new();
        for (key, value) in colors {
            if ROLES.iter().any(|role| role.key == key) {
                let color = parse_hex(&value).with_context(|| format!("“{value}” for {key} in {mode} mode isn't a colour such as #1d1d1f"))?;
                pins.insert(key, color);
            }
        }
        Ok(Some(pins))
    };
    let (light, dark) = (variant(file.light, "light")?, variant(file.dark, "dark")?);
    anyhow::ensure!(light.is_some() || dark.is_some(), "The theme has colours for neither light nor dark mode");
    Ok(Entry { name: file.name.trim().to_string(), light, dark, file: None })
}

/// A theme file: `name`, and each mode's colours (`#rrggbb` by key) in the
/// order Preferences shows them.
pub fn to_json(name: &str, light: Option<&Pins>, dark: Option<&Pins>) -> String {
    let mut json = format!("{{\n  \"name\": {}", serde_json::Value::from(name));
    for (mode, pins) in [("light", light), ("dark", dark)] {
        let Some(pins) = pins else { continue };
        let colors: Vec<String> =
            ROLES.iter().filter_map(|role| Some(format!("    \"{}\": \"{}\"", role.key, hex(*pins.get(role.key)?)))).collect();
        json += &format!(",\n  \"{mode}\": {{\n{}\n  }}", colors.join(",\n"));
    }
    json + "\n}\n"
}

/// The built-in themes, then the user's from `folder`, by name. A file
/// named as a theme before it is passed over.
pub fn load(folder: &Path) -> Vec<Entry> {
    let mut themes = builtin();
    let Ok(dir) = std::fs::read_dir(folder) else { return themes };
    let mut files: Vec<Entry> = dir
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .filter_map(|path| read(&path).map_err(|err| eprintln!("theme {}: {err:#}", path.display())).ok())
        .collect();
    files.sort_by_key(|entry| entry.name.to_lowercase());
    for entry in files {
        if !themes.iter().any(|theme| theme.name.eq_ignore_ascii_case(&entry.name)) {
            themes.push(entry);
        }
    }
    themes
}

/// `wanted`, else `wanted 2`, `wanted 3`…: a name no theme has but
/// `except`'s, the one being renamed.
pub fn unique_name(themes: &[Entry], wanted: &str, except: Option<&str>) -> String {
    let taken = |name: &str| themes.iter().any(|t| t.name.eq_ignore_ascii_case(name) && Some(t.name.as_str()) != except);
    let wanted = wanted.trim();
    let wanted = if wanted.is_empty() { "Theme" } else { wanted };
    (1..)
        .map(|n| if n == 1 { wanted.to_string() } else { format!("{wanted} {n}") })
        .find(|name| !taken(name))
        .unwrap_or_default()
}

/// A file in `folder` for a theme named `name`, which no other file has.
pub fn new_file(folder: &Path, name: &str) -> PathBuf {
    let stem: String = name.chars().map(|c| if matches!(c, '/' | '\\' | ':') || c.is_control() { '-' } else { c }).collect();
    let stem = stem.trim().trim_start_matches('.');
    let stem = if stem.is_empty() { "Theme" } else { stem };
    (1..)
        .map(|n| folder.join(if n == 1 { format!("{stem}.json") } else { format!("{stem} {n}.json") }))
        .find(|path| !path.exists())
        .unwrap_or_default()
}

pub static THEMES: [Theme; 10] = [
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
        name: "Arcade",
        light: Variant::Base(Base {
            background: 0xfcfbfa,
            foreground: 0x1c1b1f,
            muted_foreground: 0x6f6b72,
            border: 0xe6e3e1,
            raised: 0xf3f1ef,
            blue: 0xd6113f,
            red: 0xe8590c,
            green: 0x4d8c00,
            yellow: 0xc98a00,
            syntax: Syntax {
                keyword: 0xd6113f,
                string: 0x4d8c00,
                number: 0x0a6ed1,
                comment: 0x9a959e,
                function: 0x0b7fcf,
                type_: 0xb4235a,
                constant: 0x0a6ed1,
            },
        }),
        dark: Variant::Base(Base {
            background: 0x161618,
            foreground: 0xeceae6,
            muted_foreground: 0x8e8b88,
            border: 0x2a2a2e,
            raised: 0x101012,
            blue: 0xe8264f,
            red: 0xff7a45,
            green: 0xa3e635,
            yellow: 0xfbbf24,
            syntax: Syntax {
                keyword: 0xff4d6d,
                string: 0xb5f23d,
                number: 0x40a9ff,
                comment: 0x6e6a73,
                function: 0x6fd3ff,
                type_: 0xff8fab,
                constant: 0x40a9ff,
            },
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
    Theme {
        name: "Nord",
        // Nord gives no light theme: Snow Storm under Polar Night's text,
        // its Aurora darkened to read on white.
        light: Variant::Base(Base {
            background: 0xeceff4,
            foreground: 0x2e3440,
            muted_foreground: 0x4c566a,
            border: 0xd8dee9,
            raised: 0xe5e9f0,
            blue: 0x5e81ac,
            red: 0xbf616a,
            green: 0x6a8f4f,
            yellow: 0xd08770,
            syntax: Syntax {
                keyword: 0x5e81ac,
                string: 0x6a8f4f,
                number: 0xa9748f,
                comment: 0x8a94a8,
                function: 0x3f7e93,
                type_: 0x4e8786,
                constant: 0xa9748f,
            },
        }),
        dark: Variant::Base(Base {
            background: 0x2e3440,
            foreground: 0xd8dee9,
            muted_foreground: 0x8f99ab,
            border: 0x3b4252,
            raised: 0x2a2f3a,
            blue: 0x88c0d0,
            red: 0xbf616a,
            green: 0xa3be8c,
            yellow: 0xebcb8b,
            syntax: Syntax {
                keyword: 0x81a1c1,
                string: 0xa3be8c,
                number: 0xb48ead,
                comment: 0x616e88,
                function: 0x88c0d0,
                type_: 0x8fbcbb,
                constant: 0xb48ead,
            },
        }),
    },
    Theme {
        name: "Rosé Pine",
        // Dawn and Main.
        light: Variant::Base(Base {
            background: 0xfaf4ed,
            foreground: 0x575279,
            muted_foreground: 0x797593,
            border: 0xdfdad9,
            raised: 0xf2e9e1,
            blue: 0x907aa9,
            red: 0xb4637a,
            green: 0x286983,
            yellow: 0xea9d34,
            syntax: Syntax {
                keyword: 0x286983,
                string: 0xea9d34,
                number: 0xea9d34,
                comment: 0x9893a5,
                function: 0xd7827e,
                type_: 0x56949f,
                constant: 0xd7827e,
            },
        }),
        dark: Variant::Base(Base {
            background: 0x191724,
            foreground: 0xe0def4,
            muted_foreground: 0x908caa,
            border: 0x26233a,
            raised: 0x1f1d2e,
            blue: 0xc4a7e7,
            red: 0xeb6f92,
            green: 0x9ccfd8,
            yellow: 0xf6c177,
            syntax: Syntax {
                keyword: 0x31748f,
                string: 0xf6c177,
                number: 0xf6c177,
                comment: 0x6e6a86,
                function: 0xebbcba,
                type_: 0x9ccfd8,
                constant: 0xebbcba,
            },
        }),
    },
];

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{BASE, Palette, ROLES, THEMES, builtin, changes_key, hex, load, mix, new_file, palette, parse, parse_hex, see_through, to_json, unique_name};

    #[test]
    fn mixes_colours() {
        assert_eq!(mix(0x000000, 0xffffff, 0.5), 0x808080);
        assert_eq!(mix(0x102030, 0x102030, 0.7), 0x102030);
        assert_eq!(mix(0xff0000, 0x0000ff, 1.0), 0x0000ff);
    }

    #[test]
    fn see_through_colours_look_as_chosen() {
        let over = |(tint, alpha): (u32, f32), background: u32| {
            let channel = |shift: u32| {
                let (t, b) = (((tint >> shift) & 0xff) as f32, ((background >> shift) & 0xff) as f32);
                ((b + (t - b) * alpha).round() as u32) << shift
            };
            channel(16) | channel(8) | channel(0)
        };
        let near = |a: u32, b: u32| [16, 8, 0].iter().all(|s| ((a >> s) & 0xff).abs_diff((b >> s) & 0xff) <= 2);
        // Every theme's selected row, over its background, in both modes:
        // what was chosen, yet faint enough for a cell's text to show.
        for theme in builtin() {
            for dark in [false, true] {
                let p = theme.palette(dark).unwrap();
                let (tint, alpha) = see_through(p.selection, p.background, 0.5);
                assert!(alpha > 0. && alpha < 0.4, "{} {dark}: {alpha}", theme.name);
                let shown = over((tint, alpha), p.background);
                assert!(near(shown, p.selection), "{} {dark}: {shown:06x} for {:06x}", theme.name, p.selection);
            }
        }
        // A strong colour is held to the most opacity allowed, in its hue.
        let (tint, alpha) = see_through(0x0000ff, 0xffffff, 0.5);
        assert_eq!((tint, alpha), (0x0000ff, 0.5));
        assert_eq!(see_through(0x808080, 0x808080, 0.5).1, 0.);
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
    fn a_theme_keeps_its_hues_when_the_greys_change() {
        let mut themes = builtin();
        themes[0].light.as_mut().unwrap().insert("inserted".into(), 0x00ff00);
        let changes = BTreeMap::from([("background".to_string(), "#202020".to_string())]);
        let changed = palette(&themes, "TableMinus", false, Some(&changes));
        assert_eq!(changed.inserted, 0x00ff00);
        assert_ne!(changed.row_stripe, themes[0].palette(false).unwrap().row_stripe);
    }

    #[test]
    fn theme_files_round_trip() {
        let one = builtin().into_iter().find(|t| t.name == "One").unwrap();
        let (light, dark) = (one.palette(false).unwrap().pins(), one.palette(true).unwrap().pins());
        let json = to_json("My \"One\"", Some(&light), Some(&dark));
        assert!(json.starts_with("{\n  \"name\": \"My \\\"One\\\"\",\n  \"light\": {\n    \"background\": \""), "{json}");
        let read = parse(&json).unwrap();
        assert_eq!(read.name, "My \"One\"");
        assert_eq!(read.palette(false), one.palette(false));
        assert_eq!(read.palette(true), one.palette(true));
        // One mode, a few colours: the rest are mixed, unknown ones passed over.
        let read = parse(r##"{"name": " Few ", "dark": {"background": "#101010", "accent": "#f0a", "glow": "#fff"}}"##).unwrap();
        assert_eq!((read.name.as_str(), read.light.is_none()), ("Few", true));
        let p = read.palette(true).unwrap();
        assert_eq!((p.background, p.accent, p.selection_border), (0x101010, 0xff00aa, 0xff00aa));
    }

    #[test]
    fn bad_theme_files_say_why() {
        let error = |json: &str| format!("{:#}", parse(json).unwrap_err());
        assert!(error("[1, 2]").starts_with("Not a theme file"));
        assert_eq!(error(r#"{"name": "X"}"#), "The theme has colours for neither light nor dark mode");
        assert_eq!(
            error(r#"{"light": {"accent": "blue"}}"#),
            "“blue” for accent in light mode isn't a colour such as #1d1d1f"
        );
    }

    #[test]
    fn the_folder_adds_themes_by_name() {
        let folder = std::env::temp_dir().join(format!("tm-themes-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let write = |file: &str, json: &str| std::fs::write(folder.join(file), json).unwrap();
        write("b.json", r#"{"name": "Zebra", "light": {}}"#);
        write("a.json", r#"{"name": "gruvbox", "light": {}}"#);
        write("Unnamed.json", r##"{"dark": {"accent": "#ff0000"}}"##);
        write("broken.json", "{");
        write("notes.txt", "not a theme");
        let themes = load(&folder);
        let names: Vec<&str> = themes.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names[THEMES.len()..], ["Unnamed", "Zebra"], "a built-in name and a broken file are passed over");
        assert_eq!(themes.last().unwrap().file.as_deref(), Some(folder.join("b.json").as_path()));
        assert_eq!(unique_name(&themes, "Zebra", None), "Zebra 2");
        assert_eq!(unique_name(&themes, "zebra", Some("Zebra")), "zebra");
        assert_eq!(unique_name(&themes, "  ", None), "Theme");
        assert_eq!(new_file(&folder, "b"), folder.join("b 2.json"));
        assert_eq!(new_file(&folder, "../a/b:c"), folder.join("-a-b-c.json"));
        std::fs::remove_dir_all(&folder).unwrap();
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
