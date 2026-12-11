//! App-wide state, reachable from any view through `cx.global`.

use std::{path::PathBuf, sync::Arc};

use gpui_kit::{
    App, Global, Hsla, Pixels, SharedString, Window,
    component::{
        Theme, ThemeMode,
        highlighter::{LanguageRegistry, SyntaxColors},
    },
    px, rgb,
};
use tm_store::{Appearance, Density, Settings, Store};

use crate::themes::{self, Palette};

pub struct AppState {
    pub store: Arc<Store>,
    pub settings: Settings,
    /// The themes Preferences offer: the built-in ones, then the user's.
    pub themes: Vec<themes::Entry>,
    /// Counts the changes to saved connections made away from the
    /// connection list (a disposable database made or swept), which lists
    /// them again when it changes.
    pub connections: u64,
}

impl Global for AppState {}

impl AppState {
    pub fn init(cx: &mut App) {
        let store = Arc::new(Store::open_default());
        if let Err(err) = store.repair_connection_ids() {
            eprintln!("could not give saved connections their own ids: {err:#}");
        }
        let settings = store.settings();
        apply_connections(&settings);
        tune_sql_highlights();
        let themes = themes::load(&store.dir().join(themes::FOLDER));
        cx.set_global(AppState { store, settings, themes, connections: 0 });
    }

    pub fn store(cx: &App) -> Arc<Store> {
        cx.global::<AppState>().store.clone()
    }

    pub fn settings(cx: &App) -> Settings {
        cx.global::<AppState>().settings.clone()
    }

    /// Saved connections changed away from the connection list: every list
    /// reads them again.
    pub fn connections_changed(cx: &mut App) {
        cx.global_mut::<AppState>().connections += 1;
    }

    /// Save new preferences and apply them to every window.
    pub fn set_settings(settings: Settings, cx: &mut App) -> anyhow::Result<()> {
        let settings = settings.clamped();
        let saved = Self::store(cx).save_settings(&settings);
        apply_connections(&settings);
        cx.global_mut::<AppState>().settings = settings;
        crate::agents::apply_settings(cx);
        apply_appearance(None, cx);
        cx.refresh_windows();
        saved
    }

    /// The folder of the user's themes.
    pub fn themes_folder(cx: &App) -> PathBuf {
        Self::store(cx).dir().join(themes::FOLDER)
    }

    /// Read the themes folder again and colour every window by it.
    pub fn reload_themes(cx: &mut App) {
        let themes = themes::load(&Self::themes_folder(cx));
        cx.global_mut::<AppState>().themes = themes;
        apply_appearance(None, cx);
        cx.refresh_windows();
    }
}

/// The SQL grammar's highlights call every literal a string before their
/// own rules for numbers are reached, so numbers and NULL took a theme's
/// string colour. Numbers, NULL, TRUE and FALSE are matched first here.
fn tune_sql_highlights() {
    const LITERAL: &str = "(literal) @string";
    const FIRST: &str = r#"((literal) @number (#match? @number "^[-+]?([0-9]+\\.?[0-9]*|\\.[0-9]+)$"))
((literal) @constant (#match? @constant "^(?i:null)$"))
((literal) @boolean (#match? @boolean "^(?i:true|false)$"))
"#;
    let registry = LanguageRegistry::singleton();
    let Some(mut sql) = registry.language("sql") else { return };
    if sql.highlights.contains(LITERAL) && !sql.highlights.contains(FIRST) {
        sql.highlights = sql.highlights.replacen(LITERAL, &format!("{FIRST}{LITERAL}"), 1).into();
        registry.register("sql", &sql);
    }
}

/// Seconds between keep-alive pings when Preferences ask for them.
pub const KEEP_ALIVE_SECONDS: u64 = 30;

/// What Preferences say about connections opened from now on.
fn apply_connections(settings: &Settings) {
    tm_connect::set_default_keep_alive(if settings.keep_alive { KEEP_ALIVE_SECONDS } else { 0 });
}

/// What the component library is drawn for: its base text size is the
/// interface's body text plus 2 (at 15 its small text is 13 points and its
/// extra-small 11, macOS's own body and caption sizes).
const BODY_TO_BASE: u8 = 2;

/// The theme and fonts as applied, for what the component library has no
/// colours or fonts of its own for: the grid's text and pending rows, the
/// editor's line height, and the previews in Preferences.
pub struct Look {
    pub palette: Palette,
    pub dark: bool,
    /// The grid's font.
    pub grid_font: SharedString,
    /// The SQL editor's font.
    pub mono_font: SharedString,
    /// A grid row's height over its text.
    pub row_padding: Pixels,
    /// The SQL editor's line height, over its font size.
    pub line_height: f32,
    /// The font families installed, sorted.
    pub families: Arc<Vec<SharedString>>,
    /// The library's own fonts, for an empty choice.
    default_font: SharedString,
    default_mono: SharedString,
}

impl Global for Look {}

impl Look {
    pub fn get(cx: &App) -> &Look {
        cx.global::<Look>()
    }

    /// The interface's font when none is chosen.
    pub fn default_font(&self) -> &SharedString {
        &self.default_font
    }

    /// The editor's font when none is chosen.
    pub fn default_mono(&self) -> &SharedString {
        &self.default_mono
    }
}

/// The theme `settings` pick for dark mode, or light.
pub fn theme_for(settings: &Settings, dark: bool) -> &str {
    if dark && !settings.dark_theme.is_empty() { &settings.dark_theme } else { &settings.theme }
}

/// Light, dark, or whatever the system uses; the theme for each, the
/// user's colours over it, and the fonts. The grid's font size is the
/// "Font size" of old (see [`data_font_size`]).
pub fn apply_appearance(window: Option<&mut Window>, cx: &mut App) {
    let settings = AppState::settings(cx);
    match settings.appearance {
        Appearance::System => Theme::sync_system_appearance(window, cx),
        Appearance::Light => Theme::change(ThemeMode::Light, window, cx),
        Appearance::Dark => Theme::change(ThemeMode::Dark, window, cx),
    }
    if !cx.has_global::<Look>() {
        // Before anything changes them: the fonts an empty choice means.
        let mut families: Vec<SharedString> = cx.text_system().all_font_names().into_iter().map(Into::into).collect();
        families.sort_by_key(|f| f.to_lowercase());
        families.dedup();
        let theme = Theme::global(cx);
        let look = Look {
            palette: Palette::default(),
            dark: false,
            grid_font: theme.font_family.clone(),
            mono_font: theme.mono_font_family.clone(),
            row_padding: px(11.),
            line_height: 1.5,
            families: Arc::new(families),
            default_font: theme.font_family.clone(),
            default_mono: theme.mono_font_family.clone(),
        };
        cx.set_global(look);
    }
    let dark = Theme::global(cx).is_dark();
    let name = theme_for(&settings, dark);
    let changes = settings.colors.get(&themes::changes_key(name, dark));
    let colors = themes::palette(&cx.global::<AppState>().themes, name, dark, changes);
    let fonts = &settings.fonts;
    let look = cx.global::<Look>();
    // A family that isn't installed (settings from another Mac) is the
    // default one: text can't be laid out in a font that isn't there.
    let family = |name: &str, default: &SharedString| match look.families.iter().find(|f| f.as_ref() == name) {
        Some(found) => found.clone(),
        None => default.clone(),
    };
    let interface = family(&fonts.interface, &look.default_font);
    let mono = family(&fonts.editor, &look.default_mono);
    let grid_font = family(&fonts.grid, &interface);
    let editor_size = if fonts.editor_size > 0 { fonts.editor_size } else { settings.font_size };
    Theme::update(cx, |theme| {
        theme.font_family = interface.clone();
        theme.font_size = px((fonts.interface_size + BODY_TO_BASE) as f32);
        theme.mono_font_family = mono.clone();
        theme.mono_font_size = px(editor_size as f32);
        palette(theme, &colors);
    });
    let look = cx.global_mut::<Look>();
    look.palette = colors;
    look.dark = dark;
    look.grid_font = grid_font;
    look.mono_font = mono;
    look.row_padding = px(match fonts.density {
        Density::Compact => 5.,
        Density::Regular => 11.,
        Density::Spacious => 18.,
    });
    look.line_height = fonts.line_height as f32 / 10.;
}

/// The text size of the grid (the "Font size" preference).
pub fn data_font_size(cx: &App) -> Pixels {
    px(AppState::settings(cx).font_size as f32)
}

fn hex(value: u32) -> Hsla {
    rgb(value).into()
}

/// The palette over the component library's colours.
fn palette(theme: &mut Theme, p: &Palette) {
    let dark = theme.is_dark();
    let accent = hex(p.accent);
    let foreground = hex(p.text);
    let border = hex(p.border);
    let bars = hex(p.bars);
    let background = hex(p.background);
    let muted_foreground = hex(p.secondary_text);

    theme.background = background;
    theme.foreground = foreground;
    theme.border = border;
    theme.input = hex(p.control_border);
    theme.window_border = hex(p.control_border);
    theme.muted = hex(p.muted);
    theme.muted_foreground = muted_foreground;
    theme.accent = hex(p.hover);
    theme.accent_foreground = foreground;
    theme.popover = hex(p.popover);
    theme.popover_foreground = foreground;
    theme.overlay = if dark { Hsla::black().opacity(0.45) } else { Hsla::black().opacity(0.2) };

    // Text on the accent: white, unless the accent is too light for it.
    let on_accent = if luminance(p.accent) > 0.6 { hex(0x1d1d1f) } else { hex(0xffffff) };
    theme.primary = accent;
    theme.primary_hover = accent.opacity(0.9);
    theme.primary_active = accent.opacity(0.8);
    theme.primary_foreground = on_accent;
    theme.button_primary = accent;
    theme.button_primary_hover = accent.opacity(0.9);
    theme.button_primary_active = accent.opacity(0.8);
    theme.button_primary_foreground = on_accent;
    // Destructive confirmations (drop, truncate): solid red, as the primary
    // button is solid blue.
    let danger = hex(p.danger);
    theme.button_danger = danger;
    theme.button_danger_hover = danger.opacity(0.9);
    theme.button_danger_active = danger.opacity(0.8);
    theme.button_danger_foreground = hex(0xffffff);
    theme.secondary = hex(p.control);
    theme.secondary_hover = hex(p.control_hover);
    theme.secondary_active = hex(p.control_active);
    // Ghost buttons, which are mostly icons, sit quiet until hovered (then
    // `accent_foreground`) or switched on, as Zed's icon buttons do.
    theme.secondary_foreground = hex(p.icon);
    theme.button_secondary_foreground = foreground;
    theme.ring = accent;
    // Focus shows as the border turning blue, without a glow around it, as
    // in Zed.
    theme.focus_ring = false;
    theme.selection = hex(p.text_selection);
    theme.caret = accent;
    theme.link = accent;
    // Pending changes (yellow), new rows (green) and deleted ones (red).
    theme.success = hex(p.success);
    theme.warning = hex(p.warning);
    theme.danger = danger;

    theme.title_bar = bars;
    theme.title_bar_border = border;
    theme.sidebar = hex(p.sidebar);
    theme.sidebar_border = border;
    theme.sidebar_foreground = foreground;
    theme.sidebar_accent = hex(p.sidebar_highlight);
    theme.sidebar_accent_foreground = foreground;
    theme.status_bar = bars;
    theme.status_bar_border = border;

    theme.colors.list = background;
    theme.list_even = hex(p.list_stripe);
    theme.list_head = bars;
    theme.list_hover = hex(p.list_hover);
    theme.list_active = hex(p.list_selection);
    theme.list_active_border = accent.opacity(0.0);

    theme.table = background;
    theme.table_even = hex(p.row_stripe);
    theme.table_head = hex(p.header);
    theme.table_head_foreground = hex(p.header_text);
    theme.table_hover = hex(p.row_hover);
    // The table paints a selected cell's colour over the cell, its text and
    // the editor typing in it, so it's see-through (as before themes),
    // looking as chosen over the background.
    let (tint, alpha) = themes::see_through(p.selection, p.background, 0.5);
    theme.table_active = hex(tint).opacity(alpha);
    theme.table_active_border = hex(p.selection_border);
    // Stripes already part the rows: their lines stay faint.
    theme.table_row_border = hex(p.row_line);

    theme.tab_bar = bars;
    theme.tab = bars;
    theme.tab_active = background;
    theme.tab_foreground = muted_foreground;
    theme.tab_active_foreground = foreground;
    theme.tab_bar_segmented = hex(p.segmented);

    // The SQL editor, with a faint current line, in the theme's syntax
    // colours.
    let mut highlight = (*theme.highlight_theme).clone();
    highlight.style.editor_background = Some(hex(p.editor_background));
    highlight.style.editor_foreground = Some(hex(p.editor_text));
    highlight.style.editor_active_line = Some(hex(p.current_line));
    highlight.style.editor_line_number = Some(hex(p.line_number));
    highlight.style.editor_active_line_number = Some(hex(p.editor_text));
    highlight.style.syntax = syntax_colors(p);
    theme.highlight_theme = Arc::new(highlight);
}

/// How light a colour looks, from 0 to 1.
pub fn luminance(color: u32) -> f32 {
    let channel = |s: u32| ((color >> s) & 0xff) as f32 / 255.;
    0.2126 * channel(16) + 0.7152 * channel(8) + 0.0722 * channel(0)
}

/// The editor's syntax colours. The library keeps their fields private, so
/// they are read from the JSON its theme files use.
fn syntax_colors(p: &Palette) -> SyntaxColors {
    let color = |c: u32| serde_json::json!({ "color": format!("#{c:06x}") });
    let italic = serde_json::json!({ "color": format!("#{:06x}", p.comment), "font_style": "italic" });
    let json = serde_json::json!({
        "keyword": color(p.keyword),
        "string": color(p.string),
        "number": color(p.number),
        "boolean": color(p.constant),
        "constant": color(p.constant),
        "comment": italic,
        "comment.doc": italic,
        "function": color(p.function),
        "type": color(p.types),
        "variable": color(p.editor_text),
        "property": color(p.editor_text),
        "operator": color(p.editor_text),
        "punctuation": color(p.editor_text),
    });
    serde_json::from_value(json).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use gpui_kit::component::highlighter::LanguageRegistry;

    use super::{syntax_colors, tune_sql_highlights};

    #[test]
    fn sql_numbers_and_null_are_matched_before_strings() {
        tune_sql_highlights();
        tune_sql_highlights();
        let query = LanguageRegistry::singleton().language("sql").unwrap().highlights;
        let at = |pattern: &str| query.find(pattern).unwrap_or_else(|| panic!("{pattern}"));
        assert!(at("((literal) @number") < at("(literal) @string"));
        assert!(at("@constant \"^(?i:null)$\"") < at("(literal) @string"));
        assert_eq!(query.matches("((literal) @boolean").count(), 1, "tuned once");
    }
    use crate::themes::builtin;

    #[test]
    fn every_theme_colours_the_editor() {
        for theme in builtin() {
            for dark in [false, true] {
                let colors = syntax_colors(&theme.palette(dark).unwrap());
                assert!(colors.keyword.is_some() && colors.string.is_some() && colors.comment.is_some(), "{}", theme.name);
            }
        }
    }
}
