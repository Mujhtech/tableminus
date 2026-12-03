//! The ER diagram (⌘⇧R): each table a card with its columns, each foreign
//! key a line from its column to the column it references, in crow's-foot
//! notation (the fork on the referencing, many, side; bars on the one
//! side, a ring where the key may be NULL).
//!
//! Drag a card to move it (where it goes is kept for the database), drag
//! the background or scroll to pan, pinch or ⌘-scroll to zoom. Hovering or
//! selecting a table brings out its links; a double-click opens it.

use std::{
    cell::Cell,
    collections::{BTreeSet, HashMap},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use gpui_kit::{
    assets::IconName,
    component::{
        ActiveTheme as _, Icon, Sizable as _, StyledExt as _,
        button::{Button, ButtonVariants as _},
        h_flex,
        menu::{DropdownMenu as _, PopupMenuItem},
        spinner::Spinner,
        v_flex,
    },
    prelude::FluentBuilder as _,
    *,
};
use tm_core::{ColumnInfo, Database, ForeignKey, TableInfo, TableKind};
use tm_diagram::{Diagram, HEADER, ROW};
use tm_store::UiState;

use crate::state::AppState;

/// More than this many tables are left out: a diagram of thousands helps
/// no one, and reading them takes a while.
const MAX_TABLES: usize = 400;
const MIN_ZOOM: f32 = 0.1;
const MAX_ZOOM: f32 = 2.;

pub enum DiagramEvent {
    OpenTable(TableInfo),
    /// Another table was selected, or none: the details panel shows it.
    Selected,
}

impl EventEmitter<DiagramEvent> for DiagramTab {}

type Loaded = Vec<(TableInfo, Vec<ColumnInfo>, Vec<ForeignKey>)>;

enum Drag {
    /// The background: the view moves.
    Pan { from: Point<Pixels>, pan: Point<Pixels> },
    /// A card, grabbed at `grab` (diagram points from its corner).
    Card { table: usize, grab: (f32, f32), moved: bool },
}

pub struct DiagramTab {
    db: Arc<dyn Database>,
    /// Where positions are kept ([`UiState::place`]).
    place: String,
    /// Every table, of every schema.
    tables: Vec<TableInfo>,
    /// The schemas that hold tables, the default first; a menu picks one
    /// when there are several. `None` is the default schema where tables
    /// come without its name.
    schemas: Vec<Option<String>>,
    /// The one shown: only its tables are read and drawn.
    schema: Option<String>,
    /// The name of the default schema, for tables that come without one.
    default_schema: &'static str,
    /// Each schema's tables with their columns and keys, once read.
    loaded: HashMap<Option<String>, Arc<Loaded>>,
    /// Tables of the schema beyond [`MAX_TABLES`].
    left_out: usize,
    diagram: Diagram,
    positions: Vec<(f32, f32)>,
    /// Drawing order: the last on top.
    order: Vec<usize>,
    /// Read so far, of how many.
    loading: Option<(Arc<AtomicUsize>, usize)>,
    /// Set to stop a read that is no longer wanted.
    stop: Arc<AtomicBool>,
    error: Option<SharedString>,
    zoom: f32,
    /// Where the diagram's origin is, from the view's top left.
    pan: Point<Pixels>,
    drag: Option<Drag>,
    hovered: Option<usize>,
    selected: Option<usize>,
    /// The view's bounds in the window, as last drawn.
    viewport: Rc<Cell<Bounds<Pixels>>>,
    fit_pending: bool,
    /// A table to select and show once loaded.
    reveal: Option<TableInfo>,
    focus_handle: FocusHandle,
    _load: Task<()>,
    _progress: Task<()>,
}

impl DiagramTab {
    /// The diagram of `schema` (or the default one, when it holds no
    /// tables).
    pub fn new(
        db: Arc<dyn Database>,
        place: String,
        tables: Vec<TableInfo>,
        schema: Option<String>,
        cx: &mut Context<Self>,
    ) -> Self {
        let default_schema = super::default_schema(db.dialect());
        let mut this = Self {
            db,
            place,
            tables: vec![],
            schemas: vec![],
            schema,
            default_schema,
            loaded: HashMap::new(),
            left_out: 0,
            diagram: Diagram::default(),
            positions: vec![],
            order: vec![],
            loading: None,
            stop: Arc::new(AtomicBool::new(false)),
            error: None,
            zoom: 1.,
            pan: point(px(40.), px(40.)),
            drag: None,
            hovered: None,
            selected: None,
            viewport: Rc::new(Cell::new(Bounds::default())),
            fit_pending: true,
            reveal: None,
            focus_handle: cx.focus_handle(),
            _load: Task::ready(()),
            _progress: Task::ready(()),
        };
        this.set_tables(tables, cx);
        this
    }

    /// Read the shown schema's columns and keys again (⌘R), with the
    /// sidebar's current list; other schemas are read again when shown.
    pub fn set_tables(&mut self, tables: Vec<TableInfo>, cx: &mut Context<Self>) {
        let tables: Vec<TableInfo> = tables.into_iter().filter(|t| t.kind == TableKind::Table).collect();
        let mut schemas: Vec<Option<String>> = Vec::new();
        for table in &tables {
            if !schemas.contains(&table.schema) {
                schemas.push(table.schema.clone());
            }
        }
        // The default schema first, then by name.
        let default = self.default_schema;
        schemas.sort_by_key(|s| (s.as_deref().is_some_and(|s| s != default), s.clone()));
        if !schemas.contains(&self.schema) {
            self.schema = schemas.first().cloned().flatten();
        }
        self.schemas = schemas;
        self.tables = tables;
        self.loaded.clear();
        self.load(cx);
    }

    /// The schema's name, as the menu shows it.
    fn schema_label(&self, schema: &Option<String>) -> String {
        schema.clone().unwrap_or_else(|| self.default_schema.to_string())
    }

    /// Show `schema`, reading its tables the first time.
    fn show_schema(&mut self, schema: Option<String>, cx: &mut Context<Self>) {
        if schema == self.schema && (self.loading.is_some() || self.loaded.contains_key(&schema)) {
            return;
        }
        self.schema = schema;
        self.drag = None;
        if self.loaded.contains_key(&self.schema) {
            self.stop_loading();
            self.rebuild(cx);
        } else {
            self.load(cx);
        }
    }

    fn stop_loading(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.loading = None;
        self._load = Task::ready(());
        self._progress = Task::ready(());
    }

    /// Read the shown schema's tables, one by one in the background.
    fn load(&mut self, cx: &mut Context<Self>) {
        self.stop_loading();
        let all: Vec<&TableInfo> = self.tables.iter().filter(|t| t.schema == self.schema).collect();
        self.left_out = all.len().saturating_sub(MAX_TABLES);
        let tables: Vec<TableInfo> = all.into_iter().take(MAX_TABLES).cloned().collect();
        let done = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        self.stop = stop.clone();
        self.loading = Some((done.clone(), tables.len()));
        self.error = None;
        let db = self.db.clone();
        let task = cx.background_spawn(async move {
            let mut loaded = Vec::with_capacity(tables.len());
            let mut failed = None;
            for table in tables {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                match db.columns(&table) {
                    Ok(columns) => {
                        let keys = db.foreign_keys(&table).unwrap_or_default();
                        loaded.push((table, columns, keys));
                    }
                    Err(err) => failed = Some(super::error_text(&err)),
                }
                done.fetch_add(1, Ordering::Relaxed);
            }
            (loaded, failed)
        });
        let schema = self.schema.clone();
        self._load = cx.spawn(async move |this, cx| {
            let (loaded, failed) = task.await;
            this.update(cx, |this, cx| {
                if this.schema != schema {
                    return;
                }
                this.loading = None;
                if loaded.is_empty() {
                    this.error = failed.map(Into::into);
                }
                this.loaded.insert(schema, Arc::new(loaded));
                this.rebuild(cx);
            })
            .ok();
        });
        // The count of tables read, while they are.
        self._progress = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(std::time::Duration::from_millis(150)).await;
                let reading = this.update(cx, |this, cx| {
                    cx.notify();
                    this.loading.is_some()
                });
                if !matches!(reading, Ok(true)) {
                    return;
                }
            }
        });
        cx.notify();
    }

    /// The diagram of the shown schema, with the cards where they were
    /// left.
    fn rebuild(&mut self, cx: &mut Context<Self>) {
        let Some(loaded) = self.loaded.get(&self.schema).cloned() else {
            return;
        };
        self.diagram = Diagram::new(loaded.as_ref().clone());
        self.positions = self.diagram.arrange();
        let saved = AppState::store(cx).ui_state().diagram_positions.remove(&self.place).unwrap_or_default();
        for (table, position) in self.diagram.tables.iter().zip(self.positions.iter_mut()) {
            if let Some(&(x, y)) = saved.get(&table.key()) {
                *position = (x as f32, y as f32);
            }
        }
        self.order = (0..self.diagram.tables.len()).collect();
        self.hovered = None;
        self.select(None, cx);
        self.fit_pending = true;
        if let Some(table) = self.reveal.take() {
            self.show_table(&table, cx);
        }
        cx.notify();
    }

    /// Select `table` and bring it to the middle of the view.
    pub fn show_table(&mut self, table: &TableInfo, cx: &mut Context<Self>) {
        if table.schema != self.schema && self.schemas.contains(&table.schema) {
            self.reveal = Some(table.clone());
            self.show_schema(table.schema.clone(), cx);
            return;
        }
        if self.loading.is_some() {
            self.reveal = Some(table.clone());
            return;
        }
        let Some(ix) = self.diagram.tables.iter().position(|t| t.info.name == table.name && t.info.schema == table.schema)
        else {
            return;
        };
        self.select(Some(ix), cx);
        self.fit_pending = false;
        let size = self.viewport.get().size;
        let size = if size.width > px(0.) { size } else { gpui_kit::size(px(900.), px(600.)) };
        self.zoom = self.zoom.max(0.8);
        let (x, y) = self.positions[ix];
        let t = &self.diagram.tables[ix];
        self.pan = point(
            size.width / 2. - px((x + t.width / 2.) * self.zoom),
            size.height / 2. - px((y + t.height() / 2.) * self.zoom),
        );
        cx.notify();
    }

    fn select(&mut self, table: Option<usize>, cx: &mut Context<Self>) {
        if let Some(ix) = table {
            self.order.retain(|&t| t != ix);
            self.order.push(ix);
        }
        if self.selected != table {
            self.selected = table;
            cx.emit(DiagramEvent::Selected);
        }
    }

    /// Lay every card out afresh, forgetting where they were dragged.
    fn arrange(&mut self, cx: &mut Context<Self>) {
        let store = AppState::store(cx);
        let mut state = store.ui_state();
        if let Some(saved) = state.diagram_positions.get_mut(&self.place) {
            for table in &self.diagram.tables {
                saved.remove(&table.key());
            }
            if saved.is_empty() {
                state.diagram_positions.remove(&self.place);
            }
            store.save_ui_state(&state).ok();
        }
        self.positions = self.diagram.arrange();
        self.fit(cx);
    }

    /// Keep where the cards are now.
    fn save_positions(&self, cx: &App) {
        let store = AppState::store(cx);
        let mut state = store.ui_state();
        let saved = state.diagram_positions.entry(self.place.clone()).or_default();
        for (table, &(x, y)) in self.diagram.tables.iter().zip(&self.positions) {
            saved.insert(table.key(), (x.round() as i32, y.round() as i32));
        }
        store.save_ui_state(&state).ok();
    }

    /// Everything in view, at 100% at most.
    fn fit(&mut self, cx: &mut Context<Self>) {
        let size = self.viewport.get().size;
        let Some((x1, y1, x2, y2)) = tm_diagram::bounds(&self.diagram, &self.positions) else {
            return;
        };
        if size.width <= px(0.) {
            self.fit_pending = true;
            return;
        }
        let (w, h) = (f32::from(size.width), f32::from(size.height));
        let zoom = ((w - 80.) / (x2 - x1)).min((h - 80.) / (y2 - y1)).clamp(MIN_ZOOM, 1.);
        self.zoom = zoom;
        self.pan = point(px((w - (x2 - x1) * zoom) / 2. - x1 * zoom), px((h - (y2 - y1) * zoom) / 2. - y1 * zoom));
        self.fit_pending = false;
        cx.notify();
    }

    /// Zoom to `zoom`, keeping the point `at` (from the view's top left)
    /// where it is.
    fn zoom_at(&mut self, zoom: f32, at: Point<Pixels>, cx: &mut Context<Self>) {
        let zoom = zoom.clamp(MIN_ZOOM, MAX_ZOOM);
        let scale = zoom / self.zoom;
        self.pan = point(at.x - (at.x - self.pan.x) * scale, at.y - (at.y - self.pan.y) * scale);
        self.zoom = zoom;
        self.fit_pending = false;
        cx.notify();
    }

    fn zoom_by(&mut self, factor: f32, cx: &mut Context<Self>) {
        let size = self.viewport.get().size;
        let middle = point(size.width / 2., size.height / 2.);
        self.zoom_at(self.zoom * factor, middle, cx);
    }

    /// A point of the window, in the view and in the diagram.
    fn local(&self, position: Point<Pixels>) -> (Point<Pixels>, (f32, f32)) {
        let local = position - self.viewport.get().origin;
        let at = (f32::from(local.x - self.pan.x) / self.zoom, f32::from(local.y - self.pan.y) / self.zoom);
        (local, at)
    }

    /// The card on top at a diagram point.
    fn card_at(&self, (x, y): (f32, f32)) -> Option<usize> {
        self.order.iter().rev().copied().find(|&ix| {
            let (cx, cy) = self.positions[ix];
            let t = &self.diagram.tables[ix];
            x >= cx && x <= cx + t.width && y >= cy && y <= cy + t.height()
        })
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus_handle, cx);
        let (_, at) = self.local(event.position);
        match self.card_at(at) {
            Some(ix) if event.click_count >= 2 => {
                self.drag = None;
                cx.emit(DiagramEvent::OpenTable(self.diagram.tables[ix].info.clone()));
            }
            Some(ix) => {
                let (x, y) = self.positions[ix];
                self.select(Some(ix), cx);
                self.drag = Some(Drag::Card { table: ix, grab: (at.0 - x, at.1 - y), moved: false });
            }
            None => {
                self.select(None, cx);
                self.drag = Some(Drag::Pan { from: event.position, pan: self.pan });
            }
        }
        cx.notify();
    }

    fn mouse_move(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        let (_, at) = self.local(event.position);
        if event.pressed_button != Some(MouseButton::Left) {
            if self.drag.is_some() {
                self.end_drag(cx);
            }
            let hovered = self.card_at(at);
            if hovered != self.hovered {
                self.hovered = hovered;
                cx.notify();
            }
            return;
        }
        match &mut self.drag {
            Some(Drag::Pan { from, pan }) => {
                self.pan = *pan + (event.position - *from);
                self.fit_pending = false;
            }
            Some(Drag::Card { table, grab, moved }) => {
                self.positions[*table] = (at.0 - grab.0, at.1 - grab.1);
                *moved = true;
            }
            None => return,
        }
        cx.notify();
    }

    fn end_drag(&mut self, cx: &mut Context<Self>) {
        if let Some(Drag::Card { moved: true, .. }) = self.drag.take() {
            self.save_positions(cx);
        }
        cx.notify();
    }

    fn scroll(&mut self, event: &ScrollEvent, cx: &mut Context<Self>) {
        let delta = event.delta.pixel_delta(px(20.));
        if event.modifiers.platform || event.modifiers.control {
            let (local, _) = self.local(event.position);
            let factor = (1. - f32::from(delta.y) / 300.).clamp(0.5, 1.5);
            self.zoom_at(self.zoom * factor, local, cx);
        } else {
            self.pan = self.pan + delta;
            self.fit_pending = false;
            cx.notify();
        }
    }

    /// Which table's links stand out: the one held, else the one hovered.
    fn focus(&self) -> Option<usize> {
        match &self.drag {
            Some(Drag::Card { table, .. }) => Some(*table),
            _ => self.selected.or(self.hovered),
        }
    }

    /// The right panel: the selected table's columns and what it links to.
    pub fn render_inspector(&self, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let Some(ix) = self.selected else {
            return div()
                .pt_8()
                .px_4()
                .text_sm()
                .text_center()
                .text_color(theme.muted_foreground)
                .child("Select a table to see its columns and relationships.")
                .into_any_element();
        };
        let d = &self.diagram;
        let table = &d.tables[ix];
        let name = |t: usize| d.tables[t].info.display_name();
        let columns = |t: usize, cs: &[usize]| {
            cs.iter().map(|&c| d.tables[t].columns[c].name.clone()).collect::<Vec<_>>().join(", ")
        };
        let heading = |text: &'static str| {
            div()
                .pt_3()
                .pb_1()
                .text_xs()
                .font_semibold()
                .text_color(theme.muted_foreground)
                .child(text)
        };
        let line = |left: String, right: String| {
            h_flex()
                .min_h(px(24.))
                .gap_2()
                .text_sm()
                .child(div().flex_1().min_w_0().overflow_hidden().text_ellipsis().whitespace_nowrap().child(left))
                .child(
                    div()
                        .max_w(px(140.))
                        .overflow_hidden()
                        .text_ellipsis()
                        .whitespace_nowrap()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(right),
                )
        };
        let outgoing: Vec<_> = d.links.iter().filter(|l| l.from == ix).collect();
        let incoming: Vec<_> = d.links.iter().filter(|l| l.to == ix && l.from != ix).collect();
        v_flex()
            .px_3()
            .pb_3()
            .child(
                h_flex()
                    .pt_3()
                    .gap_2()
                    .font_semibold()
                    .child(Icon::new(IconName::Table).small().text_color(theme.primary))
                    .child(table.info.display_name()),
            )
            .child(heading("COLUMNS"))
            .children(table.columns.iter().map(|c| {
                let mut notes = vec![c.data_type.to_lowercase()];
                if c.primary_key {
                    notes.insert(0, "PK".into());
                } else if !c.nullable {
                    notes.push("NOT NULL".into());
                }
                line(c.name.clone(), notes.join(" · "))
            }))
            .when(!outgoing.is_empty(), |this| {
                this.child(heading("REFERENCES")).children(outgoing.iter().map(|l| {
                    v_flex()
                        .py_1()
                        .child(line(columns(l.from, &l.from_columns), if l.optional { "optional" } else { "required" }.into()))
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(format!("→ {}.{}", name(l.to), columns(l.to, &l.to_columns))),
                        )
                }))
            })
            .when(!incoming.is_empty(), |this| {
                this.child(heading("REFERENCED BY")).children(incoming.iter().map(|l| {
                    line(format!("{}.{}", name(l.from), columns(l.from, &l.from_columns)), "many".into())
                }))
            })
            .into_any_element()
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let links = self.diagram.links.len();
        let tables = self.diagram.tables.len();
        let view = cx.entity().downgrade();
        let schema = self.schema.clone();
        let schemas: Vec<(String, Option<String>)> =
            self.schemas.iter().map(|s| (self.schema_label(s), s.clone())).collect();
        h_flex()
            .h(px(super::chrome::STRIP_HEIGHT))
            .flex_shrink_0()
            .px_2()
            .gap_1()
            .border_b_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().title_bar)
            .when(schemas.len() > 1, |this| {
                this.child(
                    Button::new("diagram-schema")
                        .ghost()
                        .small()
                        .icon(IconName::FolderOpen)
                        .label(self.schema_label(&self.schema))
                        .dropdown_caret(true)
                        .dropdown_menu(move |menu, _, _| {
                            schemas.iter().fold(menu, |menu, (label, choice)| {
                                let (view, choice) = (view.clone(), choice.clone());
                                let checked = choice == schema;
                                menu.item(PopupMenuItem::new(label.clone()).checked(checked).on_click(move |_, _, cx| {
                                    let choice = choice.clone();
                                    view.update(cx, |this, cx| this.show_schema(choice, cx)).ok();
                                }))
                            })
                        }),
                )
            })
            .child(
                div()
                    .px_1()
                    .flex_shrink_0()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(if self.loading.is_some() {
                        String::new()
                    } else {
                        let mut text = format!(
                            "{tables} table{} · {links} relationship{}",
                            super::plural(tables),
                            super::plural(links)
                        );
                        let outside = self.diagram.outside;
                        if outside > 0 && self.schemas.len() > 1 {
                            text.push_str(&format!(" · {outside} to other schemas"));
                        }
                        if self.left_out > 0 {
                            text.push_str(&format!(" · the first {MAX_TABLES} tables"));
                        }
                        text
                    }),
            )
            // The hint gives way first when the tab is narrow.
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .mr_2()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_right()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child("Drag to move · pinch or ⌘-scroll to zoom · double-click to open"),
            )
            .child(
                Button::new("diagram-arrange")
                    .ghost()
                    .small()
                    .icon(IconName::LayoutGrid)
                    .label("Arrange")
                    .tooltip("Lay the tables out again")
                    .on_click(cx.listener(|this, _, _, cx| this.arrange(cx))),
            )
            .child(div().w(px(1.)).h(px(16.)).mx_1().bg(cx.theme().border))
            .child(
                Button::new("diagram-zoom-out")
                    .ghost()
                    .small()
                    .icon(IconName::Minus)
                    .tooltip("Zoom out")
                    .on_click(cx.listener(|this, _, _, cx| this.zoom_by(1. / 1.25, cx))),
            )
            .child(
                Button::new("diagram-zoom")
                    .ghost()
                    .small()
                    .label(format!("{:.0}%", self.zoom * 100.))
                    .tooltip("Actual size")
                    .on_click(cx.listener(|this, _, _, cx| this.zoom_by(1. / this.zoom, cx))),
            )
            .child(
                Button::new("diagram-zoom-in")
                    .ghost()
                    .small()
                    .icon(IconName::Plus)
                    .tooltip("Zoom in")
                    .on_click(cx.listener(|this, _, _, cx| this.zoom_by(1.25, cx))),
            )
            .child(
                Button::new("diagram-fit")
                    .ghost()
                    .small()
                    .icon(IconName::Maximize)
                    .tooltip("Fit to the window")
                    .on_click(cx.listener(|this, _, _, cx| this.fit(cx))),
            )
    }

    /// `related`: the focused table and those linked to it, when it has
    /// links; the others are dimmed.
    fn render_card(
        &self,
        ix: usize,
        focus: Option<usize>,
        related: Option<&BTreeSet<usize>>,
        ends: &[(usize, usize)],
        cx: &App,
    ) -> AnyElement {
        let theme = cx.theme();
        let z = self.zoom;
        let table = &self.diagram.tables[ix];
        let (x, y) = self.positions[ix];
        let active = focus == Some(ix);
        let dim = related.is_some_and(|r| !r.contains(&ix));
        let s = |v: f32| px(v * z);
        v_flex()
            .absolute()
            .left(self.pan.x + s(x))
            .top(self.pan.y + s(y))
            .w(s(table.width))
            .h(s(table.height()))
            .overflow_hidden()
            .rounded(s(8.))
            .border_1()
            .border_color(if active { theme.primary } else { theme.border })
            .bg(theme.background)
            .shadow_sm()
            .when(dim, |this| this.opacity(0.35))
            .child(
                h_flex()
                    .h(s(HEADER))
                    .flex_shrink_0()
                    .px(s(10.))
                    .gap(s(6.))
                    .border_b_1()
                    .border_color(theme.border)
                    .bg(if active { theme.primary.opacity(0.12) } else { theme.secondary })
                    .text_size(s(13.))
                    .font_semibold()
                    .child(Icon::new(IconName::Table).size(s(13.)).text_color(theme.primary))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(table.info.name.clone()),
                    ),
            )
            .children(table.columns.iter().enumerate().map(|(c, column)| {
                let linked = ends.contains(&(ix, c));
                h_flex()
                    .h(s(ROW))
                    .flex_shrink_0()
                    .px(s(10.))
                    .gap(s(6.))
                    .text_size(s(12.))
                    .when(linked, |this| this.bg(theme.primary.opacity(0.1)))
                    .child(
                        div().w(s(12.)).flex_shrink_0().map(|this| {
                            if column.primary_key {
                                this.child(Icon::new(IconName::KeyRound).size(s(11.)).text_color(theme.warning))
                            } else if column.foreign_key {
                                this.child(Icon::new(IconName::Link).size(s(11.)).text_color(theme.primary))
                            } else {
                                this
                            }
                        }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .when(column.primary_key, |this| this.font_medium())
                            .child(column.name.clone()),
                    )
                    .child(
                        div()
                            .max_w(s(table.width * 0.45))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_size(s(11.))
                            .text_color(theme.muted_foreground)
                            .child(column.data_type.to_lowercase()),
                    )
            }))
            .into_any_element()
    }

    /// The links, as the canvas draws them: in the view's points, each end
    /// with the side it leaves from.
    fn edges(&self, focus: Option<usize>) -> Vec<Edge> {
        let z = self.zoom;
        let at = |(x, y, side): (f32, f32, f32)| (point(self.pan.x + px(x * z), self.pan.y + px(y * z)), side);
        self.diagram
            .links
            .iter()
            .map(|link| {
                let (from, to) = self.diagram.route(link, &self.positions);
                let lit = focus.is_some_and(|f| link.from == f || link.to == f);
                Edge {
                    from: at(from),
                    to: at(to),
                    lit,
                    dim: focus.is_some_and(|f| self.diagram.links.iter().any(|l| l.from == f || l.to == f)) && !lit,
                    optional: link.optional,
                }
            })
            .collect()
    }
}

struct Edge {
    from: (Point<Pixels>, f32),
    to: (Point<Pixels>, f32),
    lit: bool,
    dim: bool,
    optional: bool,
}

/// Draw the links: a curve between the facing sides, a crow's foot where
/// it leaves the referencing table, bars (or a bar and a ring, when the
/// key may be NULL) where it meets the referenced one.
fn paint_edges(origin: Point<Pixels>, edges: &[Edge], zoom: f32, colors: (Hsla, Hsla, Hsla), window: &mut Window) {
    let (normal, lit, dim) = colors;
    // The ends stay legible zoomed out, and not heavy zoomed in.
    let z = |v: f32| px(v * zoom.clamp(0.8, 1.25));
    for edge in edges {
        let color = if edge.lit { lit } else if edge.dim { dim } else { normal };
        let width = if edge.lit { px(2.) } else { px(1.25) };
        let ((from, fs), (to, ts)) = ((origin + edge.from.0, edge.from.1), (origin + edge.to.0, edge.to.1));
        let stub = z(16.);
        let a = point(from.x + stub * fs, from.y);
        let b = point(to.x + stub * ts, to.y);
        let reach = ((b.x - a.x).abs() / 2.).max(z(50.)) + if fs == ts { (b.y - a.y).abs() * 0.15 } else { px(0.) };
        let mut line = PathBuilder::stroke(width);
        line.move_to(from);
        line.line_to(a);
        line.cubic_bezier_to(b, point(a.x + reach * fs, a.y), point(b.x + reach * ts, b.y));
        line.line_to(to);
        if let Ok(path) = line.build() {
            window.paint_path(path, color);
        }
        // Many: the fork's toes on the card's edge.
        let mut marks = PathBuilder::stroke(width);
        let toe = z(6.);
        let heel = point(from.x + z(12.) * fs, from.y);
        marks.move_to(point(from.x, from.y - toe));
        marks.line_to(heel);
        marks.line_to(point(from.x, from.y + toe));
        // One: a bar, then a second bar or, when optional, a ring.
        let bar = |marks: &mut PathBuilder, at: Pixels| {
            marks.move_to(point(to.x + at * ts, to.y - toe));
            marks.line_to(point(to.x + at * ts, to.y + toe));
        };
        bar(&mut marks, z(7.));
        if edge.optional {
            let (cx, r) = (to.x + z(15.) * ts, z(3.5));
            let ring: Vec<Point<Pixels>> = (0..=12)
                .map(|i| {
                    let t = i as f32 / 12. * std::f32::consts::TAU;
                    point(cx + r * t.cos(), to.y + r * t.sin())
                })
                .collect();
            marks.add_polygon(&ring, true);
        } else {
            bar(&mut marks, z(11.));
        }
        if let Ok(path) = marks.build() {
            window.paint_path(path, color);
        }
    }
}

/// The dots of the drawing board, moving with it.
fn paint_dots(bounds: Bounds<Pixels>, pan: Point<Pixels>, zoom: f32, color: Hsla, window: &mut Window) {
    if zoom < 0.35 {
        return;
    }
    let step = 24. * zoom;
    let size = px((1.4 * zoom).clamp(1., 2.));
    let start_x = f32::from(pan.x).rem_euclid(step);
    let start_y = f32::from(pan.y).rem_euclid(step);
    let (w, h) = (f32::from(bounds.size.width), f32::from(bounds.size.height));
    let mut y = start_y;
    while y < h {
        let mut x = start_x;
        while x < w {
            let at = bounds.origin + point(px(x), px(y));
            window.paint_quad(fill(Bounds::new(at, gpui_kit::size(size, size)), color));
            x += step;
        }
        y += step;
    }
}

impl Focusable for DiagramTab {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for DiagramTab {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.fit_pending && self.loading.is_none() && !self.diagram.tables.is_empty() {
            if self.viewport.get().size.width > px(0.) {
                self.fit(cx);
            } else {
                window.request_animation_frame();
            }
        }
        let theme = cx.theme();
        let body: AnyElement = if let Some((done, total)) = &self.loading {
            v_flex()
                .flex_1()
                .items_center()
                .justify_center()
                .gap_2()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(Spinner::new().small())
                .child(format!("Reading {} of {total} tables…", done.load(Ordering::Relaxed).min(*total)))
                .into_any_element()
        } else if self.diagram.tables.is_empty() {
            v_flex()
                .flex_1()
                .items_center()
                .justify_center()
                .text_sm()
                .text_color(if self.error.is_some() { theme.danger } else { theme.muted_foreground })
                .child(self.error.clone().unwrap_or_else(|| "No tables to draw.".into()))
                .into_any_element()
        } else {
            let focus = self.focus();
            // The columns at either end of the focused table's links.
            let ends: Vec<(usize, usize)> = focus
                .map(|f| {
                    self.diagram
                        .links
                        .iter()
                        .filter(|l| l.from == f || l.to == f)
                        .flat_map(|l| {
                            l.from_columns.iter().map(|&c| (l.from, c)).chain(l.to_columns.iter().map(|&c| (l.to, c)))
                        })
                        .collect()
                })
                .unwrap_or_default();
            let related = focus.map(|f| self.diagram.related(f)).filter(|r| !r.is_empty()).map(|mut r| {
                r.extend(focus);
                r
            });
            // Cards outside the view are not drawn.
            let size = self.viewport.get().size;
            let (vw, vh) = (f32::from(size.width).max(2000.), f32::from(size.height).max(1400.));
            let visible = |ix: &usize| {
                let (x, y) = self.positions[*ix];
                let t = &self.diagram.tables[*ix];
                let (sx, sy) = (f32::from(self.pan.x) + x * self.zoom, f32::from(self.pan.y) + y * self.zoom);
                sx < vw && sy < vh && sx + t.width * self.zoom > 0. && sy + t.height() * self.zoom > 0.
            };
            let cards: Vec<AnyElement> =
                self.order.iter().filter(|ix| visible(ix)).map(|&ix| self.render_card(ix, focus, related.as_ref(), &ends, cx)).collect();
            let edges = self.edges(focus);
            let viewport = self.viewport.clone();
            let (pan, zoom) = (self.pan, self.zoom);
            let colors = (
                theme.muted_foreground.opacity(0.6),
                theme.primary,
                theme.muted_foreground.opacity(0.18),
            );
            let dots = theme.border;
            div()
                .id("diagram-board")
                .flex_1()
                .relative()
                .overflow_hidden()
                .bg(theme.sidebar)
                .cursor(match self.drag {
                    Some(Drag::Pan { .. }) => CursorStyle::ClosedHand,
                    _ if self.hovered.is_some() => CursorStyle::PointingHand,
                    _ => CursorStyle::Arrow,
                })
                .child(
                    canvas(
                        move |bounds, _, _| viewport.set(bounds),
                        move |bounds, _, window, _| {
                            paint_dots(bounds, pan, zoom, dots, window);
                            paint_edges(bounds.origin, &edges, zoom, colors, window);
                        },
                    )
                    .absolute()
                    .size_full(),
                )
                .children(cards)
                .on_mouse_down(MouseButton::Left, cx.listener(|this, event, window, cx| this.mouse_down(event, window, cx)))
                .on_mouse_move(cx.listener(|this, event, _, cx| this.mouse_move(event, cx)))
                .on_mouse_up(MouseButton::Left, cx.listener(|this, _, _, cx| this.end_drag(cx)))
                .on_mouse_up_out(MouseButton::Left, cx.listener(|this, _, _, cx| this.end_drag(cx)))
                .on_scroll(cx.listener(|this, event, _, cx| this.scroll(event, cx)))
                .on_pinch(cx.listener(|this, event: &PinchEvent, _, cx| {
                    let (local, _) = this.local(event.position);
                    this.zoom_at(this.zoom * (1. + event.delta), local, cx);
                }))
                .into_any_element()
        };
        v_flex()
            .key_context("Diagram")
            .track_focus(&self.focus_handle)
            .size_full()
            .child(self.render_toolbar(cx))
            .child(body)
    }
}

/// Where a diagram's cards are kept for `config`'s database.
pub fn place(config: &tm_core::ConnectionConfig) -> String {
    UiState::place(config.id, config.current_database())
}
