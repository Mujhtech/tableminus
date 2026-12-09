//! App-wide state, reachable from any view through `cx.global`.

use std::sync::Arc;

use gpui_kit::{
    App, Global, Hsla, Pixels, Window,
    component::{Theme, ThemeMode, highlighter::SyntaxColors},
    px, rgb,
};
use tm_store::{Appearance, Settings, Store};

use crate::themes::{self, Palette, Syntax};

pub struct AppState {
    pub store: Arc<Store>,
    pub settings: Settings,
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
        cx.set_global(AppState { store, settings, connections: 0 });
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
}

/// Seconds between keep-alive pings when Preferences ask for them.
pub const KEEP_ALIVE_SECONDS: u64 = 30;

/// What Preferences say about connections opened from now on.
fn apply_connections(settings: &Settings) {
    tm_connect::set_default_keep_alive(if settings.keep_alive { KEEP_ALIVE_SECONDS } else { 0 });
}

/// The interface's base text size. The component library is drawn for 16;
/// at 15 its small text is 13 points and its extra-small 11, macOS's own
/// body and caption sizes.
const UI_FONT_SIZE: f32 = 15.;

/// Light, dark, or whatever the system uses; and the font sizes. The
/// "Font size" preference is for data, as in TablePlus: the grid and the
/// SQL editor (see [`data_font_size`]); the rest of the interface keeps
/// its own size.
pub fn apply_appearance(window: Option<&mut Window>, cx: &mut App) {
    let settings = AppState::settings(cx);
    match settings.appearance {
        Appearance::System => Theme::sync_system_appearance(window, cx),
        Appearance::Light => Theme::change(ThemeMode::Light, window, cx),
        Appearance::Dark => Theme::change(ThemeMode::Dark, window, cx),
    }
    let data = px(settings.font_size as f32);
    let chosen = themes::find(&settings.theme);
    Theme::update(cx, |theme| {
        theme.font_size = px(UI_FONT_SIZE);
        theme.mono_font_size = data;
        let colors = chosen.palette(theme.is_dark());
        palette(theme, &colors);
    });
}

/// The text size of the grid and the SQL editor (the "Font size" preference).
pub fn data_font_size(cx: &App) -> Pixels {
    px(AppState::settings(cx).font_size as f32)
}

fn hex(value: u32) -> Hsla {
    rgb(value).into()
}

/// The chosen theme's colours over the component library's defaults. The
/// default, TableMinus, is quiet and macOS-like: soft graphite (not black)
/// in dark mode, white and light grey in light mode, system blue for focus
/// and selection.
fn palette(theme: &mut Theme, p: &Palette) {
    let dark = theme.is_dark();
    let blue = hex(p.blue);
    let foreground = hex(p.foreground);
    let border = hex(p.border);
    let raised = hex(p.raised);
    let background = hex(p.background);
    let muted_foreground = hex(p.muted_foreground);

    theme.background = background;
    theme.foreground = foreground;
    theme.border = border;
    theme.input = hex(p.input);
    theme.window_border = hex(p.input);
    theme.muted = hex(p.muted);
    theme.muted_foreground = muted_foreground;
    theme.accent = hex(p.accent);
    theme.accent_foreground = foreground;
    theme.popover = hex(p.popover);
    theme.popover_foreground = foreground;
    theme.overlay = if dark { Hsla::black().opacity(0.45) } else { Hsla::black().opacity(0.2) };

    theme.primary = blue;
    theme.primary_hover = blue.opacity(0.9);
    theme.primary_active = blue.opacity(0.8);
    theme.primary_foreground = hex(0xffffff);
    theme.button_primary = blue;
    theme.button_primary_hover = blue.opacity(0.9);
    theme.button_primary_active = blue.opacity(0.8);
    theme.button_primary_foreground = hex(0xffffff);
    // Destructive confirmations (drop, truncate): solid red, as the primary
    // button is solid blue.
    let red = hex(p.red);
    theme.button_danger = red;
    theme.button_danger_hover = red.opacity(0.9);
    theme.button_danger_active = red.opacity(0.8);
    theme.button_danger_foreground = hex(0xffffff);
    theme.secondary = hex(p.secondary);
    theme.secondary_hover = hex(p.secondary_hover);
    theme.secondary_active = hex(p.secondary_active);
    // Ghost buttons, which are mostly icons, sit quiet until hovered (then
    // `accent_foreground`) or switched on, as Zed's icon buttons do.
    theme.secondary_foreground = hex(p.secondary_foreground);
    theme.button_secondary_foreground = foreground;
    theme.ring = blue;
    // Focus shows as the border turning blue, without a glow around it, as
    // in Zed.
    theme.focus_ring = false;
    theme.selection = blue.opacity(if dark { 0.4 } else { 0.25 });
    theme.caret = blue;
    theme.link = blue;
    // Pending changes (yellow), new rows (green) and deleted ones (red).
    if let Some(green) = p.green {
        theme.success = hex(green);
    }
    if let Some(yellow) = p.yellow {
        theme.warning = hex(yellow);
    }
    if p.green.is_some() {
        theme.danger = red;
    }

    theme.title_bar = raised;
    theme.title_bar_border = border;
    theme.sidebar = raised;
    theme.sidebar_border = border;
    theme.sidebar_foreground = foreground;
    theme.sidebar_accent = hex(p.sidebar_accent);
    theme.sidebar_accent_foreground = foreground;
    theme.status_bar = raised;
    theme.status_bar_border = border;

    theme.colors.list = background;
    theme.list_even = hex(p.list_even);
    theme.list_head = raised;
    theme.list_hover = hex(p.list_hover);
    theme.list_active = blue.opacity(if dark { 0.3 } else { 0.14 });
    theme.list_active_border = blue.opacity(0.0);

    theme.table = background;
    theme.table_even = hex(p.table_even);
    theme.table_head = raised;
    theme.table_head_foreground = muted_foreground;
    theme.table_hover = hex(p.table_hover);
    theme.table_active = blue.opacity(if dark { 0.32 } else { 0.16 });
    theme.table_active_border = blue;
    // Stripes already part the rows: their lines stay faint.
    theme.table_row_border = hex(p.row_border);

    theme.tab_bar = raised;
    theme.tab = raised;
    theme.tab_active = background;
    theme.tab_foreground = muted_foreground;
    theme.tab_active_foreground = foreground;
    theme.tab_bar_segmented = hex(p.segmented);

    // The SQL editor sits on the window background, with a faint current
    // line, in the theme's syntax colours.
    let mut highlight = (*theme.highlight_theme).clone();
    highlight.style.editor_background = Some(background);
    highlight.style.editor_foreground = Some(foreground);
    highlight.style.editor_active_line = Some(hex(p.active_line));
    highlight.style.editor_line_number = Some(hex(p.line_number));
    highlight.style.editor_active_line_number = Some(foreground);
    if let Some(syntax) = &p.syntax {
        highlight.style.syntax = syntax_colors(syntax, p.foreground);
    }
    theme.highlight_theme = Arc::new(highlight);
}

/// The editor's syntax colours. The library keeps their fields private, so
/// they are read from the JSON its theme files use.
fn syntax_colors(s: &Syntax, foreground: u32) -> SyntaxColors {
    let color = |c: u32| serde_json::json!({ "color": format!("#{c:06x}") });
    let json = serde_json::json!({
        "keyword": color(s.keyword),
        "string": color(s.string),
        "number": color(s.number),
        "boolean": color(s.constant),
        "constant": color(s.constant),
        "comment": { "color": format!("#{:06x}", s.comment), "font_style": "italic" },
        "comment.doc": { "color": format!("#{:06x}", s.comment), "font_style": "italic" },
        "function": color(s.function),
        "type": color(s.type_),
        "variable": color(foreground),
        "property": color(foreground),
        "operator": color(foreground),
        "punctuation": color(foreground),
    });
    serde_json::from_value(json).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::syntax_colors;
    use crate::themes::THEMES;

    #[test]
    fn every_theme_colours_the_editor() {
        for theme in THEMES.iter().filter(|t| t.palette(true).syntax.is_some()) {
            for dark in [false, true] {
                let p = theme.palette(dark);
                let colors = syntax_colors(&p.syntax.unwrap(), p.foreground);
                assert!(colors.keyword.is_some() && colors.string.is_some() && colors.comment.is_some(), "{}", theme.name);
            }
        }
    }
}
