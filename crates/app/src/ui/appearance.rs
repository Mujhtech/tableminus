//! Preferences → Appearance: light, dark or the system's; the theme for
//! each mode, picked from pictures of them; the fonts of the interface, the
//! grid and the SQL editor; and every colour, changed by hand over the
//! theme's, with a picture of what it colours. Changes show at once in
//! every window.

use std::{cell::OnceCell, collections::HashMap, rc::Rc};

use gpui_kit::{
    assets::IconName,
    component::{
        ActiveTheme as _, Disableable as _, IndexPath, Sizable as _, StyledExt as _,
        button::{Button, ButtonVariants as _},
        color_picker::{ColorPickerEvent, ColorPickerState, ColorSelect},
        h_flex,
        input::{InputEvent, InputState, NumberInput, NumberInputEvent, StepAction},
        searchable_list::{SearchableListItem, SearchableVec},
        select::{Select, SelectEvent, SelectState},
        tab::{Tab, TabBar},
        v_flex,
    },
    prelude::FluentBuilder as _,
    *,
};
use tm_store::{Appearance, Density, Settings};

use super::{
    settings::{Row, section},
    toast::{Toast, ToastExt as _},
};
use crate::{
    state::{AppState, Look, theme_for},
    themes::{self, Area, Palette, ROLES},
};

const APPEARANCES: [Appearance; 3] = [Appearance::System, Appearance::Light, Appearance::Dark];
const DENSITIES: [Density; 3] = [Density::Compact, Density::Regular, Density::Spacious];

/// A font in a font menu, shown in its own face.
#[derive(Clone)]
struct FontItem {
    /// Empty: the default.
    family: SharedString,
    label: SharedString,
    /// Shown in this face; the default's is the font it stands for.
    face: SharedString,
    /// A heading between groups, not a font.
    heading: bool,
}

impl SearchableListItem for FontItem {
    type Value = SharedString;

    fn title(&self) -> SharedString {
        self.label.clone()
    }

    fn render(&self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        if self.heading {
            return div().text_xs().text_color(cx.theme().muted_foreground).child(self.label.clone());
        }
        div().font_family(self.face.clone()).child(self.label.clone())
    }

    fn render_highlighted(&self, _: &str, window: &mut Window, cx: &mut App) -> impl IntoElement {
        self.render(window, cx)
    }

    fn value(&self) -> &SharedString {
        &self.family
    }

    fn matches(&self, query: &str) -> bool {
        !self.heading && self.label.to_lowercase().contains(&query.to_lowercase())
    }

    fn disabled(&self) -> bool {
        self.heading
    }
}

type FontMenu = Entity<SelectState<SearchableVec<FontItem>>>;

thread_local! {
    /// The installed families that are monospaced, measured once.
    static MONOSPACED: OnceCell<Rc<Vec<SharedString>>> = const { OnceCell::new() };
}

/// The families whose `i` is as wide as their `M`.
fn monospaced(cx: &App) -> Rc<Vec<SharedString>> {
    MONOSPACED.with(|cell| {
        cell.get_or_init(|| {
            let text = cx.text_system();
            let wide = |family: &SharedString| {
                let id = text.resolve_font(&font(family.clone()));
                let (Ok(i), Ok(m)) = (text.advance(id, px(16.), 'i'), text.advance(id, px(16.), 'M')) else {
                    return false;
                };
                // Symbol fonts have neither.
                i.width > px(1.) && (i.width - m.width).abs() < px(0.01)
            };
            Rc::new(Look::get(cx).families.iter().filter(|f| !f.starts_with('.') && wide(f)).cloned().collect())
        })
        .clone()
    })
}

/// Which font menu.
#[derive(Clone, Copy)]
enum FontArea {
    Interface,
    Grid,
    Editor,
}

pub struct AppearancePane {
    /// The gallery shows the themes for dark mode, else light.
    gallery_dark: bool,
    /// The mode last shown, for the gallery to follow it when it changes.
    shown_dark: bool,
    /// The colours listed.
    area: Area,
    interface_font: FontMenu,
    grid_font: FontMenu,
    editor_font: FontMenu,
    interface_size: Entity<InputState>,
    grid_size: Entity<InputState>,
    editor_size: Entity<InputState>,
    line_height: Entity<InputState>,
    /// A colour picker per colour, by key, made as its area is first shown.
    pickers: HashMap<&'static str, Entity<ColorPickerState>>,
    _subscriptions: Vec<Subscription>,
}

impl AppearancePane {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let settings = AppState::settings(cx);
        let look = Look::get(cx);
        let families = look.families.clone();
        let (default_font, default_mono) = (look.default_font().clone(), look.default_mono().clone());
        let gallery_dark = look.dark;
        let item = |family: &SharedString| FontItem {
            family: family.clone(),
            label: family.clone(),
            face: family.clone(),
            heading: false,
        };
        let heading = |label: &str| FontItem {
            family: format!("\0{label}").into(),
            label: label.to_string().into(),
            face: SharedString::default(),
            heading: true,
        };
        let shown = families.iter().filter(|f| !f.starts_with('.'));
        let mut interface = vec![FontItem {
            family: SharedString::default(),
            label: "System Font".into(),
            face: default_font.clone(),
            heading: false,
        }];
        interface.extend(shown.clone().map(item));
        let mut grid = vec![FontItem {
            family: SharedString::default(),
            label: "Same as Interface".into(),
            face: default_font.clone(),
            heading: false,
        }];
        grid.extend(shown.clone().map(item));
        // Code is read in columns: monospaced fonts first.
        let mono = monospaced(cx);
        let mut editor = vec![FontItem {
            family: SharedString::default(),
            label: format!("{default_mono} (Default)").into(),
            face: default_mono.clone(),
            heading: false,
        }];
        editor.push(heading("Monospaced"));
        editor.extend(mono.iter().map(item));
        editor.push(heading("Other Fonts"));
        editor.extend(shown.filter(|f| !mono.contains(f)).map(item));
        let menu = |items: Vec<FontItem>, chosen: &str, window: &mut Window, cx: &mut Context<Self>| {
            let ix = items.iter().position(|i| i.family.as_ref() == chosen).unwrap_or(0);
            cx.new(|cx| SelectState::new(SearchableVec::new(items), Some(IndexPath::new(ix)), window, cx).searchable(true))
        };
        let interface_font = menu(interface, &settings.fonts.interface, window, cx);
        let grid_font = menu(grid, &settings.fonts.grid, window, cx);
        let editor_font = menu(editor, &settings.fonts.editor, window, cx);
        // Their − and + step here, so a click is saved at once.
        let number = |value: String, window: &mut Window, cx: &mut Context<Self>| {
            cx.new(|cx| {
                let mut input = InputState::new(window, cx).default_value(value);
                input.set_step(None, window, cx);
                input
            })
        };
        let interface_size = number(settings.fonts.interface_size.to_string(), window, cx);
        let grid_size = number(settings.font_size.to_string(), window, cx);
        let editor_size = number(editor_size_of(&settings).to_string(), window, cx);
        let line_height = number(line_height_text(settings.fonts.line_height), window, cx);

        let on_font = |area: FontArea| {
            move |this: &mut Self, _: &FontMenu, event: &SelectEvent<SearchableVec<FontItem>>, window: &mut Window, cx: &mut Context<Self>| {
                let SelectEvent::Confirm(Some(family)) = event else { return };
                if family.starts_with('\0') {
                    return;
                }
                let family = family.to_string();
                this.change(
                    move |s| match area {
                        FontArea::Interface => s.fonts.interface = family,
                        FontArea::Grid => s.fonts.grid = family,
                        FontArea::Editor => s.fonts.editor = family,
                    },
                    window,
                    cx,
                );
            }
        };
        // A number typed, then Enter or a click away.
        let typed = |field: fn(&mut Settings, &str)| {
            move |this: &mut Self, input: &Entity<InputState>, event: &InputEvent, window: &mut Window, cx: &mut Context<Self>| {
                if matches!(event, InputEvent::Blur | InputEvent::PressEnter { .. }) {
                    let text = input.read(cx).value().trim().to_string();
                    this.change(move |s| field(s, &text), window, cx);
                }
            }
        };
        let stepped = |field: fn(&mut Settings, bool)| {
            move |this: &mut Self, _: &Entity<InputState>, event: &NumberInputEvent, window: &mut Window, cx: &mut Context<Self>| {
                let NumberInputEvent::Step(action) = event;
                let up = *action == StepAction::Increment;
                this.change(move |s| field(s, up), window, cx);
            }
        };
        let _subscriptions = vec![
            cx.subscribe_in(&interface_font, window, on_font(FontArea::Interface)),
            cx.subscribe_in(&grid_font, window, on_font(FontArea::Grid)),
            cx.subscribe_in(&editor_font, window, on_font(FontArea::Editor)),
            cx.subscribe_in(&interface_size, window, typed(|s, v| s.fonts.interface_size = v.parse().unwrap_or(s.fonts.interface_size))),
            cx.subscribe_in(&interface_size, window, stepped(|s, up| s.fonts.interface_size = step(s.fonts.interface_size, up))),
            cx.subscribe_in(&grid_size, window, typed(|s, v| s.font_size = v.parse().unwrap_or(s.font_size))),
            cx.subscribe_in(&grid_size, window, stepped(|s, up| s.font_size = step(s.font_size, up))),
            cx.subscribe_in(&editor_size, window, typed(|s, v| s.fonts.editor_size = v.parse().unwrap_or(s.fonts.editor_size))),
            cx.subscribe_in(&editor_size, window, stepped(|s, up| s.fonts.editor_size = step(editor_size_of(s), up))),
            cx.subscribe_in(
                &line_height,
                window,
                typed(|s, v| {
                    if let Ok(height) = v.parse::<f32>() {
                        s.fonts.line_height = (height * 10.).round().clamp(0., 255.) as u8;
                    }
                }),
            ),
            cx.subscribe_in(&line_height, window, stepped(|s, up| s.fonts.line_height = step(s.fonts.line_height, up))),
            // The theme changed: the colours shown follow, here and in the
            // pickers (the system turning dark, say).
            cx.observe_global_in::<Look>(window, |this, window, cx| this.sync(window, cx)),
        ];
        let mut this = Self {
            gallery_dark,
            shown_dark: gallery_dark,
            area: Area::Interface,
            interface_font,
            grid_font,
            editor_font,
            interface_size,
            grid_size,
            editor_size,
            line_height,
            pickers: HashMap::new(),
            _subscriptions,
        };
        this.make_pickers(window, cx);
        this
    }

    fn change(&mut self, f: impl FnOnce(&mut Settings), window: &mut Window, cx: &mut Context<Self>) {
        let mut settings = AppState::settings(cx);
        f(&mut settings);
        if let Err(err) = AppState::set_settings(settings, cx) {
            window.push_toast(Toast::error(format!("Could not save preferences: {}", super::error_text(&err))), cx);
        }
        self.sync(window, cx);
    }

    /// The numbers and colours shown, as saved and applied.
    fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let settings = AppState::settings(cx);
        let set = |input: &Entity<InputState>, text: String, window: &mut Window, cx: &mut Context<Self>| {
            input.update(cx, |input, cx| {
                if input.value() != text {
                    input.set_value(text, window, cx);
                }
            });
        };
        set(&self.interface_size, settings.fonts.interface_size.to_string(), window, cx);
        set(&self.grid_size, settings.font_size.to_string(), window, cx);
        set(&self.editor_size, editor_size_of(&settings).to_string(), window, cx);
        set(&self.line_height, line_height_text(settings.fonts.line_height), window, cx);
        let (palette, dark) = (Look::get(cx).palette, Look::get(cx).dark);
        // Turned light or dark: the gallery shows that mode's themes.
        if dark != self.shown_dark {
            self.shown_dark = dark;
            self.gallery_dark = dark;
        }
        for (key, picker) in &self.pickers {
            let Some(color) = palette.get(key) else { continue };
            picker.update(cx, |picker, cx| {
                if picker.value().map(to_u32) != Some(color) {
                    picker.set_value(rgb(color), window, cx);
                }
            });
        }
        cx.notify();
    }

    /// Pickers for the colours of the area shown.
    fn make_pickers(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let palette = Look::get(cx).palette;
        for role in ROLES.iter().filter(|r| r.area == self.area) {
            if self.pickers.contains_key(role.key) {
                continue;
            }
            let color = palette.get(role.key).unwrap_or_default();
            let picker = cx.new(|cx| ColorPickerState::new(window, cx).default_value(rgb(color)));
            let key = role.key;
            let subscription = cx.subscribe_in(&picker, window, move |this, _, event: &ColorPickerEvent, window, cx| {
                let ColorPickerEvent::Change(Some(color)) = event else { return };
                let color = to_u32(*color);
                if Look::get(cx).palette.get(key) != Some(color) {
                    this.set_color(key, Some(color), window, cx);
                }
            });
            self._subscriptions.push(subscription);
            self.pickers.insert(key, picker);
        }
    }

    /// Pin colour `key` of the theme shown (or let it be the theme's).
    fn set_color(&mut self, key: &str, color: Option<u32>, window: &mut Window, cx: &mut Context<Self>) {
        let dark = Look::get(cx).dark;
        self.change(
            move |s| {
                let changes_key = themes::changes_key(theme_for(s, dark), dark);
                let changes = s.colors.entry(changes_key.clone()).or_default();
                match color {
                    Some(color) => changes.insert(key.to_string(), themes::hex(color)),
                    None => changes.remove(key),
                };
                if changes.is_empty() {
                    s.colors.remove(&changes_key);
                }
            },
            window,
            cx,
        );
    }

    fn reset_colors(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let dark = Look::get(cx).dark;
        self.change(move |s| drop(s.colors.remove(&themes::changes_key(theme_for(s, dark), dark))), window, cx);
    }

    fn pick_theme(&mut self, name: SharedString, dark: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.change(
            move |s| {
                // Picked apart from now on: the dark mode's theme stays as it was.
                if s.dark_theme.is_empty() {
                    s.dark_theme = s.theme.clone();
                }
                if dark { s.dark_theme = name.to_string() } else { s.theme = name.to_string() }
            },
            window,
            cx,
        );
    }

    fn render_themes(&self, settings: &Settings, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (muted, border) = (theme.muted_foreground, theme.border);
        let appearance_ix = APPEARANCES.iter().position(|a| *a == settings.appearance).unwrap_or(0);
        let appearance = TabBar::new("appearance")
            .segmented()
            .small()
            .child(Tab::new().label("System"))
            .child(Tab::new().label("Light"))
            .child(Tab::new().label("Dark"))
            .selected_index(appearance_ix)
            .on_click(cx.listener(|this, ix: &usize, window, cx| this.change(|s| s.appearance = APPEARANCES[*ix], window, cx)));
        let dark = self.gallery_dark;
        let mode = TabBar::new("gallery-mode")
            .segmented()
            .small()
            .child(Tab::new().label("Light Mode"))
            .child(Tab::new().label("Dark Mode"))
            .selected_index(dark as usize)
            .on_click(cx.listener(|this, ix: &usize, _, cx| {
                this.gallery_dark = *ix == 1;
                cx.notify();
            }));
        let chosen = theme_for(settings, dark).to_string();
        // Which mode's theme is in use, and when.
        let in_use = dark == Look::get(cx).dark;
        let note: SharedString = match settings.appearance {
            Appearance::System => {
                let mode = if dark { "dark" } else { "light" };
                if in_use { format!("In use now, while macOS is {mode}") } else { format!("Used while macOS is {mode}") }.into()
            }
            _ if in_use => "In use now".into(),
            Appearance::Light => "Not in use while Appearance is Light".into(),
            Appearance::Dark => "Not in use while Appearance is Dark".into(),
        };
        let entries = cx.global::<AppState>().themes.clone();
        let cards = entries.iter().filter_map(|entry| {
            let palette = entry.palette(dark)?;
            let name: SharedString = entry.name.clone().into();
            let selected = entry.name == chosen;
            Some(self.card(name, palette, selected, dark, cx))
        });
        section_box(
            "Theme",
            v_flex()
                .child(
                    h_flex()
                        .min_h(px(46.))
                        .px_3()
                        .py_2()
                        .gap_4()
                        .child(div().flex_1().text_sm().child("Appearance"))
                        .child(appearance),
                )
                .child(
                    v_flex()
                        .border_t_1()
                        .border_color(border)
                        .px_3()
                        .pt_3()
                        .pb_4()
                        .gap_3()
                        .child(
                            h_flex()
                                .gap_3()
                                .child(mode)
                                .child(div().flex_1().text_xs().text_color(muted).child(note)),
                        )
                        .child(div().flex().flex_wrap().gap_3().children(cards)),
                ),
            cx,
        )
    }

    /// A theme as a small picture of a window in it, its name under it.
    fn card(&self, name: SharedString, p: Palette, selected: bool, dark: bool, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let ring = if selected { theme.primary } else { theme.transparent };
        let c = |color: u32| rgb(color);
        let ink = |width: f32, color: u32| div().w(px(width)).h(px(3.)).rounded(px(1.5)).bg(rgb(color));
        let row = |bg: Option<u32>, widths: [f32; 3], text: u32| {
            h_flex()
                .h(px(9.))
                .px(px(4.))
                .gap(px(4.))
                .when_some(bg, |d, bg| d.bg(rgb(bg)))
                .children(widths.map(|w| ink(w, text)))
        };
        let picture = v_flex()
            .h(px(86.))
            .w_full()
            .rounded(px(6.))
            .overflow_hidden()
            .border_1()
            .border_color(c(p.border))
            .bg(c(p.background))
            .child(
                h_flex()
                    .h(px(12.))
                    .flex_shrink_0()
                    .px(px(5.))
                    .gap(px(3.))
                    .bg(c(p.bars))
                    .border_b_1()
                    .border_color(c(p.border))
                    .children([0xff5f57, 0xfebc2e, 0x28c840].map(|dot| div().size(px(4.)).rounded_full().bg(rgb(dot))))
                    .child(div().flex_1())
                    .child(div().w(px(18.)).h(px(5.)).rounded(px(2.)).bg(c(p.accent))),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .items_start()
                    .child(
                        v_flex()
                            .w(px(34.))
                            .h_full()
                            .flex_shrink_0()
                            .bg(c(p.sidebar))
                            .border_r_1()
                            .border_color(c(p.border))
                            .pt(px(5.))
                            .px(px(3.))
                            .gap(px(3.))
                            .child(ink(14., p.secondary_text))
                            .child(h_flex().h(px(7.)).px(px(2.)).rounded(px(2.)).bg(c(p.list_selection)).child(ink(18., p.text)))
                            .child(div().px(px(2.)).child(ink(20., p.text)))
                            .child(div().px(px(2.)).child(ink(15., p.text))),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .child(row(Some(p.header), [10., 16., 12.], p.header_text).border_b_1().border_color(c(p.border)))
                            .child(row(None, [8., 22., 12.], p.cell_text))
                            .child(row(Some(p.row_stripe), [8., 16., 14.], p.cell_text))
                            .child(row(Some(p.selection), [8., 20., 10.], p.cell_text))
                            .child(row(Some(p.row_stripe), [8., 14., 12.], p.cell_text))
                            .child(div().flex_1())
                            .child(
                                h_flex()
                                    .h(px(13.))
                                    .px(px(4.))
                                    .gap(px(3.))
                                    .bg(c(p.editor_background))
                                    .border_t_1()
                                    .border_color(c(p.border))
                                    .child(ink(14., p.keyword))
                                    .child(ink(10., p.editor_text))
                                    .child(ink(12., p.keyword))
                                    .child(ink(16., p.string))
                                    .child(ink(6., p.number)),
                            ),
                    ),
            );
        v_flex()
            .id(ElementId::Name(format!("theme-{name}").into()))
            .w(px(140.))
            .gap_1()
            .cursor_pointer()
            .child(div().p(px(2.)).rounded(px(9.)).border_2().border_color(ring).child(picture))
            .child(
                div()
                    .text_xs()
                    .text_center()
                    .when(selected, |d| d.font_semibold())
                    .when(!selected, |d| d.text_color(theme.muted_foreground))
                    .child(name.clone()),
            )
            .on_click(cx.listener(move |this, _, window, cx| this.pick_theme(name.clone(), dark, window, cx)))
            .into_any_element()
    }

    fn render_fonts(&self, settings: &Settings, cx: &mut Context<Self>) -> AnyElement {
        let font = |menu: &FontMenu| Select::new(menu).small().w(px(200.)).menu_max_h(px(320.));
        let number = |input: &Entity<InputState>| div().w(px(104.)).child(NumberInput::new(input).small());
        let density_ix = DENSITIES.iter().position(|d| *d == settings.fonts.density).unwrap_or(1);
        let density = TabBar::new("density")
            .segmented()
            .small()
            .child(Tab::new().label("Compact"))
            .child(Tab::new().label("Regular"))
            .child(Tab::new().label("Spacious"))
            .selected_index(density_ix)
            .on_click(cx.listener(|this, ix: &usize, window, cx| this.change(|s| s.fonts.density = DENSITIES[*ix], window, cx)));
        section(
            Some("Fonts"),
            vec![
                Row::new("Interface")
                    .description("Menus, lists, buttons; body text in points")
                    .control(h_flex().gap_2().child(font(&self.interface_font)).child(number(&self.interface_size))),
                Row::new("Data grid")
                    .description("Cells and column headers")
                    .control(h_flex().gap_2().child(font(&self.grid_font)).child(number(&self.grid_size))),
                Row::new("Row height").description("How much room a row gives its text").control(density),
                Row::new("SQL editor")
                    .description("Queries, DDL and other code")
                    .control(h_flex().gap_2().child(font(&self.editor_font)).child(number(&self.editor_size))),
                Row::new("Line height").description("Times the editor's font size").control(number(&self.line_height)),
            ],
            cx,
        )
    }

    fn render_colors(&self, settings: &Settings, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let look = Look::get(cx);
        let (palette, dark) = (look.palette, look.dark);
        let theme = cx.theme();
        let (muted, border, accent) = (theme.muted_foreground, theme.border, theme.primary);
        let name = theme_for(settings, dark).to_string();
        let changes = settings.colors.get(&themes::changes_key(&name, dark)).cloned().unwrap_or_default();
        let area_ix = Area::ALL.iter().position(|a| *a == self.area).unwrap_or(0);
        let tabs = Area::ALL.iter().fold(TabBar::new("color-area").segmented().small(), |bar, area| {
            bar.child(Tab::new().label(area.label()))
        });
        let tabs = tabs.selected_index(area_ix).on_click(cx.listener(|this, ix: &usize, window, cx| {
            this.area = Area::ALL[*ix];
            this.make_pickers(window, cx);
            cx.notify();
        }));
        let reset_all = Button::new("reset-colors")
            .ghost()
            .small()
            .label("Reset All")
            .disabled(changes.is_empty())
            .on_click(cx.listener(|this, _, window, cx| this.reset_colors(window, cx)));
        let mode = if dark { "dark" } else { "light" };
        let rows = ROLES.iter().filter(|r| r.area == self.area).enumerate().map(|(ix, role)| {
            let changed = changes.contains_key(role.key);
            let key = role.key;
            h_flex()
                .min_h(px(38.))
                .px_3()
                .gap_3()
                .border_t_1()
                .border_color(border)
                .when(ix == 0, |d| d.border_t_0())
                .child(
                    h_flex()
                        .flex_1()
                        .gap_2()
                        .text_sm()
                        .child(div().size(px(6.)).rounded_full().when(changed, |d| d.bg(accent)))
                        .child(role.label),
                )
                .when(changed, |d| {
                    d.child(
                        Button::new(("reset", ix))
                            .ghost()
                            .xsmall()
                            .icon(IconName::RotateCcw)
                            .tooltip("Use the theme's colour")
                            .on_click(cx.listener(move |this, _, window, cx| this.set_color(key, None, window, cx))),
                    )
                })
                .children(self.pickers.get(key).map(|picker| ColorSelect::new(picker).small().w(px(124.))))
        });
        let preview = match self.area {
            Area::Interface => interface_preview(&palette),
            Area::Grid => grid_preview(&palette, look, settings, window),
            Area::Editor => editor_preview(&palette, look, settings),
        };
        section_box(
            "Colors",
            v_flex()
                .child(
                    v_flex()
                        .px_3()
                        .pt_3()
                        .pb_3()
                        .gap_3()
                        .child(h_flex().gap_3().child(tabs).child(div().flex_1()).child(reset_all))
                        .child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .child(format!("{name} in {mode} mode. What you change here stays with this theme and mode.")),
                        )
                        .child(preview),
                )
                .child(v_flex().border_t_1().border_color(border).children(rows)),
            cx,
        )
    }
}

impl Render for AppearancePane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let settings = AppState::settings(cx);
        v_flex()
            .gap_5()
            .child(self.render_themes(&settings, cx))
            .child(self.render_fonts(&settings, cx))
            .child(self.render_colors(&settings, window, cx))
    }
}

/// A group under a heading, drawn as Preferences' other groups are, with
/// what it holds laid out by the caller.
fn section_box(heading: &'static str, body: impl IntoElement, cx: &App) -> AnyElement {
    let theme = cx.theme();
    v_flex()
        .flex_shrink_0()
        .gap_1p5()
        .child(div().px_1().text_xs().font_semibold().text_color(theme.muted_foreground).child(heading))
        .child(
            div()
                .rounded(px(8.))
                .border_1()
                .border_color(theme.border)
                .bg(theme.foreground.opacity(0.025))
                .overflow_hidden()
                .child(body),
        )
        .into_any_element()
}

/// One more, or one less.
fn step(n: u8, up: bool) -> u8 {
    if up { n.saturating_add(1) } else { n.saturating_sub(1) }
}

fn editor_size_of(settings: &Settings) -> u8 {
    if settings.fonts.editor_size > 0 { settings.fonts.editor_size } else { settings.font_size }
}

fn line_height_text(tenths: u8) -> String {
    format!("{:.1}", tenths as f32 / 10.)
}

fn to_u32(color: Hsla) -> u32 {
    let rgba = Rgba::from(color);
    let channel = |v: f32| (v * 255.).round().clamp(0., 255.) as u32;
    channel(rgba.r) << 16 | channel(rgba.g) << 8 | channel(rgba.b)
}

/// A frame for a preview.
fn frame(p: &Palette) -> Div {
    div().w_full().rounded(px(6.)).overflow_hidden().border_1().border_color(rgb(p.border))
}

/// The interface in its colours: a toolbar, the sidebar, buttons and a menu.
fn interface_preview(p: &Palette) -> AnyElement {
    let c = |color: u32| rgb(color);
    let text = |s: &'static str, color: u32| div().text_xs().text_color(rgb(color)).child(s);
    let button = |label: &'static str, bg: u32, fg: u32, border: Option<u32>| {
        div()
            .px_2()
            .py(px(3.))
            .rounded(px(5.))
            .bg(rgb(bg))
            .when_some(border, |d, b| d.border_1().border_color(rgb(b)))
            .text_xs()
            .text_color(rgb(fg))
            .child(label)
    };
    let badge = |label: &'static str, color: u32| {
        h_flex()
            .gap_1()
            .child(div().size(px(6.)).rounded_full().bg(rgb(color)))
            .child(div().text_xs().text_color(rgb(p.secondary_text)).child(label))
    };
    let on_accent = if crate::state::luminance(p.accent) > 0.6 { 0x1d1d1f } else { 0xffffff };
    frame(p)
        .bg(c(p.background))
        .child(
            h_flex()
                .h(px(30.))
                .px_3()
                .gap_2()
                .bg(c(p.bars))
                .border_b_1()
                .border_color(c(p.border))
                .child(h_flex().gap_1().children([0xff5f57, 0xfebc2e, 0x28c840].map(|dot| div().size(px(8.)).rounded_full().bg(rgb(dot)))))
                .child(div().flex_1())
                .child(
                    h_flex()
                        .p(px(2.))
                        .rounded(px(5.))
                        .bg(c(p.segmented))
                        .child(div().px_2().rounded(px(4.)).bg(c(p.background)).child(text("Data", p.text)))
                        .child(div().px_2().child(text("Structure", p.secondary_text))),
                )
                .child(div().flex_1())
                .child(text("●", p.icon)),
        )
        .child(
            h_flex()
                .h(px(150.))
                .items_start()
                .child(
                    v_flex()
                        .w(px(130.))
                        .h_full()
                        .bg(c(p.sidebar))
                        .border_r_1()
                        .border_color(c(p.border))
                        .p_2()
                        .gap_1()
                        .child(text("TABLES", p.secondary_text))
                        .child(div().px_2().py(px(2.)).rounded(px(4.)).bg(c(p.list_selection)).child(text("orders", p.text)))
                        .child(div().px_2().py(px(2.)).rounded(px(4.)).bg(c(p.list_hover)).child(text("customers", p.text)))
                        .child(div().px_2().py(px(2.)).rounded(px(4.)).bg(c(p.list_stripe)).child(text("products", p.text)))
                        .child(div().px_2().py(px(2.)).rounded(px(4.)).bg(c(p.sidebar_highlight)).child(text("invoices", p.text))),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .p_3()
                        .gap_2()
                        .child(
                            h_flex()
                                .gap_1()
                                .child(div().text_sm().text_color(c(p.text)).child("Drop table"))
                                .child(div().px_1().bg(c(p.text_selection)).text_sm().text_color(c(p.text)).child("orders")),
                        )
                        .child(text("Its rows go with it.", p.secondary_text))
                        .child(
                            h_flex()
                                .gap_2()
                                .child(button("Cancel", p.control, p.text, Some(p.control_border)))
                                .child(button("Save", p.accent, on_accent, None))
                                .child(button("Drop", p.danger, 0xffffff, None)),
                        )
                        .child(
                            h_flex()
                                .gap_3()
                                .child(badge("Connected", p.success))
                                .child(badge("Pending", p.warning))
                                .child(badge("Failed", p.danger)),
                        ),
                )
                .child(
                    v_flex()
                        .mt_3()
                        .mr_3()
                        .w(px(110.))
                        .p_1()
                        .rounded(px(6.))
                        .bg(c(p.popover))
                        .border_1()
                        .border_color(c(p.border))
                        .child(div().px_2().py(px(2.)).child(text("Copy", p.text)))
                        .child(div().px_2().py(px(2.)).rounded(px(4.)).bg(c(p.hover)).child(text("Copy as SQL", p.text)))
                        .child(div().px_2().py(px(2.)).bg(c(p.muted)).child(text("Paste", p.secondary_text))),
                ),
        )
        .into_any_element()
}

/// Rows in the grid's colours, font and density: plain, striped, hovered,
/// selected, new, changed and deleted.
fn grid_preview(p: &Palette, look: &Look, settings: &Settings, window: &Window) -> AnyElement {
    let _ = window;
    let size = px(settings.font_size as f32);
    let height = size + look.row_padding;
    let c = |color: u32| rgb(color);
    let widths = [44., 120., 90., 110.];
    let header = ["id", "customer", "total", "note"];
    // Text, its colour, and whether a number (right-aligned).
    let cell = |text: &'static str, color: u32, number: bool, w: f32| {
        div()
            .w(px(w))
            .px_2()
            .flex()
            .items_center()
            .h_full()
            .overflow_hidden()
            .whitespace_nowrap()
            .when(number, |d| d.justify_end())
            .text_color(rgb(color))
            .child(text)
    };
    let row = |cells: [(&'static str, bool); 4], bg: Option<Hsla>| {
        h_flex()
            .h(height)
            .border_b_1()
            .border_color(c(p.row_line))
            .when_some(bg, |d, bg| d.bg(bg))
            .children(cells.into_iter().zip(widths).map(|((text, number), w)| {
                let color = if text == "NULL" { p.null_text } else if number { p.number_text } else { p.cell_text };
                cell(text, color, number, w).when(text == "NULL", |d| d.italic())
            }))
    };
    let solid = |color: u32| Some(Hsla::from(rgb(color)));
    let faint = |color: u32, alpha: f32| Some(Hsla::from(rgb(color)).opacity(alpha));
    frame(p)
        .bg(c(p.background))
        .font_family(look.grid_font.clone())
        .text_size(size)
        .child(
            h_flex()
                .h(size + px(13.))
                .bg(c(p.header))
                .border_b_1()
                .border_color(c(p.border))
                .children(header.into_iter().zip(widths).map(|(name, w)| cell(name, p.header_text, false, w))),
        )
        .child(row([("1", true), ("Anna", false), ("53.50", true), ("NULL", false)], None))
        .child(row([("2", true), ("Bruno", false), ("97.00", true), ("Gift wrap", false)], solid(p.row_stripe)))
        .child(
            h_flex()
                .h(height)
                .bg(c(p.selection))
                .border_b_1()
                .border_color(c(p.row_line))
                .child(cell("3", p.number_text, true, widths[0]))
                .child(cell("Chidi", p.cell_text, false, widths[1]).h_full().border_1().border_color(c(p.selection_border)))
                .child(cell("50.50", p.number_text, true, widths[2]))
                .child(cell("Selected", p.cell_text, false, widths[3])),
        )
        .child(row([("4", true), ("Dana", false), ("94.00", true), ("Hovered", false)], solid(p.row_hover)))
        .child(row([("5", true), ("Ebere", false), ("47.50", true), ("New row", false)], faint(p.inserted, 0.22)))
        .child(
            h_flex()
                .h(height)
                .bg(Hsla::from(c(p.modified)).opacity(0.08))
                .border_b_1()
                .border_color(c(p.row_line))
                .child(cell("6", p.number_text, true, widths[0]))
                .child(cell("Femi", p.cell_text, false, widths[1]))
                .child(cell("91.00", p.number_text, true, widths[2]).bg(Hsla::from(c(p.modified)).opacity(0.25)))
                .child(cell("Changed", p.cell_text, false, widths[3])),
        )
        .child(
            row([("7", true), ("Gozie", false), ("134.50", true), ("Deleted", false)], faint(p.deleted, 0.14))
                .text_color(c(p.secondary_text))
                .line_through(),
        )
        .into_any_element()
}

/// A query in the editor's colours, font and line height.
fn editor_preview(p: &Palette, look: &Look, settings: &Settings) -> AnyElement {
    let size = px(editor_size_of(settings) as f32);
    let c = |color: u32| rgb(color);
    let (kw, tx, st, nu, cm, fu, ty, co) =
        (p.keyword, p.editor_text, p.string, p.number, p.comment, p.function, p.types, p.constant);
    let lines: [&[(&str, u32)]; 6] = [
        &[("-- Revenue by day, paid orders only", cm)],
        &[("SELECT ", kw), ("day", tx), (", ", tx), ("sum", fu), ("(total)::", tx), ("numeric", ty), (" AS ", kw), ("revenue", tx)],
        &[("FROM ", kw), ("orders", tx)],
        &[("WHERE ", kw), ("status ", tx), ("= ", tx), ("'paid'", st), (" AND ", kw), ("refunded ", tx), ("= ", tx), ("FALSE", co)],
        &[("GROUP BY ", kw), ("day ", tx), ("ORDER BY ", kw), ("2", nu), (" DESC", kw)],
        &[("LIMIT ", kw), ("100", nu), (";", tx)],
    ];
    // The cursor's line, and a selected word on another.
    let (current, selected) = (3, (2, 1));
    let line_height = size * look.line_height;
    frame(p)
        .bg(c(p.editor_background))
        .py_1()
        .font_family(look.mono_font.clone())
        .text_size(size)
        .children(lines.iter().enumerate().map(|(ix, spans)| {
            h_flex()
                .h(line_height)
                .when(ix == current, |d| d.bg(c(p.current_line)))
                .child(
                    div()
                        .w(px(34.))
                        .pr_3()
                        .flex()
                        .justify_end()
                        .text_color(c(if ix == current { p.editor_text } else { p.line_number }))
                        .child((ix + 1).to_string()),
                )
                .children(spans.iter().enumerate().map(move |(at, (text, color))| {
                    div()
                        .whitespace_nowrap()
                        .text_color(c(*color))
                        .when(*color == cm, |d| d.italic())
                        .when((ix, at) == selected, |d| d.bg(c(p.text_selection)))
                        .child(*text)
                }))
        }))
        .into_any_element()
}
