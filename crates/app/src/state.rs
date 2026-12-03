//! App-wide state, reachable from any view through `cx.global`.

use std::sync::Arc;

use gpui_kit::{
    App, Global, Hsla, Pixels, Window,
    component::{Theme, ThemeMode},
    px, rgb,
};
use tm_store::{Appearance, Settings, Store};

pub struct AppState {
    pub store: Arc<Store>,
    pub settings: Settings,
}

impl Global for AppState {}

impl AppState {
    pub fn init(cx: &mut App) {
        let store = Arc::new(Store::open_default());
        let settings = store.settings();
        cx.set_global(AppState { store, settings });
    }

    pub fn store(cx: &App) -> Arc<Store> {
        cx.global::<AppState>().store.clone()
    }

    pub fn settings(cx: &App) -> Settings {
        cx.global::<AppState>().settings.clone()
    }

    /// Save new preferences and apply them to every window.
    pub fn set_settings(settings: Settings, cx: &mut App) -> anyhow::Result<()> {
        let settings = settings.clamped();
        let saved = Self::store(cx).save_settings(&settings);
        cx.global_mut::<AppState>().settings = settings;
        apply_appearance(None, cx);
        cx.refresh_windows();
        saved
    }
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
    Theme::update(cx, |theme| {
        theme.font_size = px(UI_FONT_SIZE);
        theme.mono_font_size = data;
        palette(theme);
    });
}

/// The text size of the grid and the SQL editor (the "Font size" preference).
pub fn data_font_size(cx: &App) -> Pixels {
    px(AppState::settings(cx).font_size as f32)
}

fn hex(value: u32) -> Hsla {
    rgb(value).into()
}

/// Quiet, macOS-like colours over the component library's defaults: soft
/// graphite (not black) in dark mode, white and light grey in light mode,
/// system blue for focus and selection.
fn palette(theme: &mut Theme) {
    let dark = theme.is_dark();
    let blue = if dark { hex(0x0a84ff) } else { hex(0x007aff) };
    let shade = |dark_value: u32, light_value: u32| if dark { hex(dark_value) } else { hex(light_value) };

    let background = shade(0x1e1e1e, 0xffffff);
    let foreground = shade(0xe5e5e5, 0x1d1d1f);
    let muted_foreground = shade(0x8e8e93, 0x6e6e73);
    let border = shade(0x323232, 0xe2e2e4);
    let raised = shade(0x262626, 0xf5f5f7);

    theme.background = background;
    theme.foreground = foreground;
    theme.border = border;
    theme.input = shade(0x3a3a3c, 0xd2d2d7);
    theme.window_border = shade(0x3a3a3c, 0xd2d2d7);
    theme.muted = shade(0x2a2a2a, 0xf2f2f4);
    theme.muted_foreground = muted_foreground;
    theme.accent = shade(0x2f2f31, 0xebebed);
    theme.accent_foreground = foreground;
    theme.popover = shade(0x2a2a2c, 0xffffff);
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
    // Destructive confirmations (drop, truncate): solid system red, as the
    // primary button is solid blue.
    let red = if dark { hex(0xff453a) } else { hex(0xff3b30) };
    theme.button_danger = red;
    theme.button_danger_hover = red.opacity(0.9);
    theme.button_danger_active = red.opacity(0.8);
    theme.button_danger_foreground = hex(0xffffff);
    theme.secondary = shade(0x2f2f31, 0xf0f0f2);
    theme.secondary_hover = shade(0x38383a, 0xe8e8ea);
    theme.secondary_active = shade(0x404042, 0xe0e0e2);
    // Ghost buttons, which are mostly icons, sit quiet until hovered (then
    // `accent_foreground`) or switched on, as Zed's icon buttons do.
    theme.secondary_foreground = shade(0xa1a1a6, 0x5e5e63);
    theme.button_secondary_foreground = foreground;
    theme.ring = blue;
    // Focus shows as the border turning blue, without a glow around it, as
    // in Zed.
    theme.focus_ring = false;
    theme.selection = blue.opacity(if dark { 0.4 } else { 0.25 });
    theme.caret = blue;
    theme.link = blue;

    theme.title_bar = raised;
    theme.title_bar_border = border;
    theme.sidebar = raised;
    theme.sidebar_border = border;
    theme.sidebar_foreground = foreground;
    theme.sidebar_accent = shade(0x333335, 0xe6e6e8);
    theme.sidebar_accent_foreground = foreground;
    theme.status_bar = raised;
    theme.status_bar_border = border;

    theme.colors.list = background;
    theme.list_even = shade(0x222222, 0xfafafa);
    theme.list_head = raised;
    theme.list_hover = shade(0x2c2c2e, 0xf0f0f2);
    theme.list_active = blue.opacity(if dark { 0.3 } else { 0.14 });
    theme.list_active_border = blue.opacity(0.0);

    theme.table = background;
    theme.table_even = shade(0x232323, 0xf7f7f9);
    theme.table_head = raised;
    theme.table_head_foreground = muted_foreground;
    theme.table_hover = shade(0x29292b, 0xf0f0f2);
    theme.table_active = blue.opacity(if dark { 0.32 } else { 0.16 });
    theme.table_active_border = blue;
    // Stripes already part the rows: their lines stay faint.
    theme.table_row_border = shade(0x262626, 0xf0f0f2);

    theme.tab_bar = raised;
    theme.tab = raised;
    theme.tab_active = background;
    theme.tab_foreground = muted_foreground;
    theme.tab_active_foreground = foreground;
    theme.tab_bar_segmented = shade(0x2c2c2e, 0xe9e9eb);

    // The SQL editor sits on the window background, with a faint current line.
    let mut highlight = (*theme.highlight_theme).clone();
    highlight.style.editor_background = Some(background);
    highlight.style.editor_active_line = Some(shade(0x242426, 0xf6f8fb));
    highlight.style.editor_line_number = Some(shade(0x5a5a5e, 0xb0b0b5));
    theme.highlight_theme = Arc::new(highlight);
}
