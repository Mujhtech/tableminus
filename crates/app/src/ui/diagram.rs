//! The ER diagram (⌘⇧R): each table a card with its columns, each foreign
//! key a line from its column to the column it references, in crow's-foot
//! notation (the fork on the referencing, many, side; bars on the one
//! side, a ring where the key may be NULL).
//!
//! Drag a card to move it (where it goes is kept for the database), drag
//! the background or scroll to pan, pinch or ⌘-scroll to zoom. Hovering or
//! selecting a table brings out its links; a double-click opens it.
//!
//! The board is painted, not laid out: a drag redraws every card each
//! frame, and hundreds of cards of a dozen rows each are too many elements
//! for that. Each card's text is cut to fit once, when the tables are read;
//! zoomed out too far to read, rows are drawn as bars.

use std::{
    cell::Cell,
    collections::{BTreeSet, HashMap},
    fmt::Write as _,
    path::PathBuf,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use gpui_kit::{
    assets::IconName,
    component::{
        ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _,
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

use super::{
    actions::{ActualSize, Deselect, ZoomIn, ZoomOut, ZoomToFit, ZoomToSelection},
    toast::{Toast, ToastExt as _},
};
use crate::state::AppState;

/// More than this many tables are left out: a diagram of thousands helps
/// no one, and reading them takes a while.
const MAX_TABLES: usize = 400;
const MIN_ZOOM: f32 = 0.1;
const MAX_ZOOM: f32 = 2.;
/// The minimap's width; its height follows the diagram's shape.
const MINIMAP_WIDTH: f32 = 200.;
/// How long the view takes to glide where it is sent.
const GLIDE: Duration = Duration::from_millis(220);
/// Below this zoom the rows' text is too small to read, and drawn as bars.
const READABLE_ROWS: f32 = 0.5;
/// And below this, the tables' names.
const READABLE_NAMES: f32 = 0.3;
/// Card text sizes at 100%.
const NAME_SIZE: f32 = 13.;
const COLUMN_SIZE: f32 = 12.;
const TYPE_SIZE: f32 = 11.;
/// A card's side padding, its icon column and the gap after it.
const PAD: f32 = 10.;
const ICON: f32 = 12.;
const GAP: f32 = 6.;

pub enum DiagramEvent {
    OpenTable(TableInfo),
    /// Another table was selected, or none: the details panel shows it.
    Selected,
}

impl EventEmitter<DiagramEvent> for DiagramTab {}

type Loaded = Vec<(TableInfo, Vec<ColumnInfo>, Vec<ForeignKey>)>;

/// A card's text, cut to fit its width at 100% (text widths scale with
/// the zoom, so it fits at any).
struct CardText {
    name: SharedString,
    /// The name's width at 100%, for its bar when zoomed out.
    name_width: f32,
    rows: Vec<RowText>,
}

struct RowText {
    name: SharedString,
    name_width: f32,
    data_type: SharedString,
    type_width: f32,
    primary_key: bool,
    foreign_key: bool,
}

/// A card as one frame draws it.
struct CardPaint {
    text: Rc<CardText>,
    /// Its top left, in the view's points.
    at: Point<Pixels>,
    width: f32,
    height: f32,
    active: bool,
    dim: bool,
    /// Rows at the ends of the focused table's links.
    linked: Vec<usize>,
}

#[derive(Clone, Copy)]
struct Palette {
    /// The board behind the cards.
    board: Hsla,
    background: Hsla,
    header: Hsla,
    active_header: Hsla,
    border: Hsla,
    primary: Hsla,
    foreground: Hsla,
    muted: Hsla,
    key: Hsla,
}

impl Palette {
    /// The theme's.
    fn of(cx: &App) -> Palette {
        let theme = cx.theme();
        Palette {
            board: theme.sidebar,
            background: theme.background,
            header: theme.secondary,
            active_header: theme.primary.opacity(0.12),
            border: theme.border,
            primary: theme.primary,
            foreground: theme.foreground,
            muted: theme.muted_foreground,
            key: theme.warning,
        }
    }

    /// The colours a dimmed card is drawn in: each faded into the board.
    /// Mixed in, not laid over as a veil: a layer draws its text after all
    /// its quads, so a veil would fade the card but not its text.
    fn faded(&self) -> Palette {
        let fade = |c: Hsla| c.blend(self.board.opacity(0.65));
        Palette {
            board: self.board,
            background: fade(self.background),
            header: fade(self.header),
            active_header: fade(self.active_header),
            border: fade(self.border),
            primary: fade(self.primary),
            foreground: fade(self.foreground),
            muted: fade(self.muted),
            key: fade(self.key),
        }
    }
}

/// The view on its way where it was sent (Fit, a zoom button, a table
/// shown): the diagram point at its middle, and the zoom, from and to.
struct Glide {
    from: ((f32, f32), f32),
    to: ((f32, f32), f32),
    start: Instant,
}

enum Drag {
    /// The background: the view moves.
    Pan { from: Point<Pixels>, pan: Point<Pixels> },
    /// A card, grabbed at `grab` (diagram points from its corner).
    Card { table: usize, grab: (f32, f32), moved: bool },
    /// In the minimap: the view follows the pointer.
    Minimap,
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
    /// Each card's text, cut to fit, in the font it was measured in.
    texts: Vec<Rc<CardText>>,
    texts_font: SharedString,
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
    glide: Option<Glide>,
    drag: Option<Drag>,
    hovered: Option<usize>,
    /// The link under the pointer, when no card is.
    hovered_link: Option<usize>,
    /// Where the pointer is over the board, in the window; `None` once it
    /// leaves. Hover follows it as the view moves under a still pointer.
    pointer: Option<Point<Pixels>>,
    /// Where the hover label goes, from the view's top left.
    label_at: Point<Pixels>,
    selected: Option<usize>,
    /// The view's bounds in the window, as last drawn.
    viewport: Rc<Cell<Bounds<Pixels>>>,
    /// The minimap's bounds in the window, as last drawn; empty when it
    /// is not shown.
    minimap: Rc<Cell<Bounds<Pixels>>>,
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
            texts: vec![],
            texts_font: SharedString::default(),
            positions: vec![],
            order: vec![],
            loading: None,
            stop: Arc::new(AtomicBool::new(false)),
            error: None,
            zoom: 1.,
            pan: point(px(40.), px(40.)),
            glide: None,
            drag: None,
            hovered: None,
            hovered_link: None,
            pointer: None,
            label_at: point(px(0.), px(0.)),
            selected: None,
            viewport: Rc::new(Cell::new(Bounds::default())),
            minimap: Rc::new(Cell::new(Bounds::default())),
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
        self.texts.clear();
        self.positions = self.diagram.arrange();
        let saved = AppState::store(cx).ui_state().diagram_positions.remove(&self.place).unwrap_or_default();
        for (table, position) in self.diagram.tables.iter().zip(self.positions.iter_mut()) {
            if let Some(&(x, y)) = saved.get(&table.key()) {
                *position = (x as f32, y as f32);
            }
        }
        self.order = (0..self.diagram.tables.len()).collect();
        self.hovered = None;
        self.hovered_link = None;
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
        let zoom = self.target().1.max(0.8);
        self.glide_to(self.middle_of(ix), zoom, cx);
    }

    /// The middle of a table's card, in the diagram.
    fn middle_of(&self, ix: usize) -> (f32, f32) {
        let (x, y) = self.positions[ix];
        let t = &self.diagram.tables[ix];
        (x + t.width / 2., y + t.height() / 2.)
    }

    /// The view's size, or a likely one before it is first drawn.
    fn view_size(&self) -> Size<Pixels> {
        let size = self.viewport.get().size;
        if size.width > px(0.) { size } else { gpui_kit::size(px(900.), px(600.)) }
    }

    /// Where the view is going (or is): the diagram point at its middle,
    /// and the zoom.
    fn target(&self) -> ((f32, f32), f32) {
        match &self.glide {
            Some(glide) => glide.to,
            None => (self.middle_now(), self.zoom),
        }
    }

    /// The diagram point at the view's middle now, mid-glide or not.
    fn middle_now(&self) -> (f32, f32) {
        let size = self.view_size();
        (f32::from(size.width / 2. - self.pan.x) / self.zoom, f32::from(size.height / 2. - self.pan.y) / self.zoom)
    }

    /// Put the diagram point `middle` at the view's middle, at `zoom`.
    fn place_view(&mut self, (x, y): (f32, f32), zoom: f32) {
        let size = self.view_size();
        self.zoom = zoom;
        self.pan = point(size.width / 2. - px(x * zoom), size.height / 2. - px(y * zoom));
    }

    /// Send the view there: eased, once the diagram is on screen; at once
    /// while it is first laid out.
    fn glide_to(&mut self, middle: (f32, f32), zoom: f32, cx: &mut Context<Self>) {
        let zoom = zoom.clamp(MIN_ZOOM, MAX_ZOOM);
        if self.fit_pending || self.viewport.get().size.width <= px(0.) {
            self.glide = None;
            self.place_view(middle, zoom);
        } else {
            self.glide = Some(Glide { from: (self.middle_now(), self.zoom), to: (middle, zoom), start: Instant::now() });
        }
        self.fit_pending = false;
        cx.notify();
    }

    /// Move the view along its glide; each frame until it arrives. The
    /// zoom changes by the same ratio each moment, the middle at an even
    /// pace, both easing out.
    fn advance_glide(&mut self, window: &mut Window) {
        let Some(glide) = &self.glide else {
            return;
        };
        let t = (glide.start.elapsed().as_secs_f32() / GLIDE.as_secs_f32()).min(1.);
        let e = 1. - (1. - t).powi(3);
        let (((x0, y0), z0), ((x1, y1), z1)) = (glide.from, glide.to);
        let zoom = (z0.ln() + (z1.ln() - z0.ln()) * e).exp();
        let middle = (x0 + (x1 - x0) * e, y0 + (y1 - y0) * e);
        if t >= 1. {
            self.glide = None;
        } else {
            window.request_animation_frame();
        }
        self.place_view(middle, zoom);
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
        self.glide_to(((x1 + x2) / 2., (y1 + y2) / 2.), zoom, cx);
    }

    /// The selected table filling the view, at 100% at most.
    fn zoom_to_selection(&mut self, cx: &mut Context<Self>) {
        let Some(ix) = self.selected else {
            return;
        };
        let size = self.view_size();
        let t = &self.diagram.tables[ix];
        let (w, h) = (f32::from(size.width), f32::from(size.height));
        let zoom = ((w - 120.) / t.width).min((h - 120.) / t.height()).min(1.);
        self.glide_to(self.middle_of(ix), zoom, cx);
    }

    /// Zoom to `zoom`, keeping the point `at` (from the view's top left)
    /// where it is.
    fn zoom_at(&mut self, zoom: f32, at: Point<Pixels>, cx: &mut Context<Self>) {
        self.glide = None;
        let zoom = zoom.clamp(MIN_ZOOM, MAX_ZOOM);
        let scale = zoom / self.zoom;
        self.pan = point(at.x - (at.x - self.pan.x) * scale, at.y - (at.y - self.pan.y) * scale);
        self.zoom = zoom;
        self.fit_pending = false;
        cx.notify();
    }

    /// Zoom about the view's middle, eased; pressed again on the way, from
    /// where it was going.
    fn zoom_by(&mut self, factor: f32, cx: &mut Context<Self>) {
        let (middle, zoom) = self.target();
        self.glide_to(middle, zoom * factor, cx);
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
        self.glide = None;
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

    /// What is under the pointer: a card, else a link. Whether that
    /// changed; the label then moves to the pointer.
    fn update_hover(&mut self) -> bool {
        let (card, link, local) = match self.pointer {
            Some(pointer) if self.drag.is_none() && !self.minimap.get().contains(&pointer) => {
                let (local, at) = self.local(pointer);
                let card = self.card_at(at);
                (card, if card.is_none() { self.link_at(local) } else { None }, local)
            }
            _ => (None, None, self.label_at),
        };
        if (card, link) == (self.hovered, self.hovered_link) {
            return false;
        }
        (self.hovered, self.hovered_link, self.label_at) = (card, link, local);
        true
    }

    /// The link whose line passes within a few points of `local`, the
    /// nearest if several do.
    fn link_at(&self, local: Point<Pixels>) -> Option<usize> {
        const NEAR: f32 = 5.;
        let (x, y) = (f32::from(local.x), f32::from(local.y));
        let mut best: Option<(f32, usize)> = None;
        for (ix, edge) in self.edges(&Focused::default()).iter().enumerate() {
            let line = curve(edge.from, edge.to, self.zoom);
            let points = line.points(16);
            let (mut x1, mut y1, mut x2, mut y2) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
            for p in &points {
                let (px_, py_) = (f32::from(p.x), f32::from(p.y));
                (x1, y1, x2, y2) = (x1.min(px_), y1.min(py_), x2.max(px_), y2.max(py_));
            }
            if x < x1 - NEAR || x > x2 + NEAR || y < y1 - NEAR || y > y2 + NEAR {
                continue;
            }
            let distance = points.windows(2).map(|w| to_segment((x, y), w[0], w[1])).fold(f32::MAX, f32::min);
            if distance <= NEAR && best.is_none_or(|(d, _)| distance < d) {
                best = Some((distance, ix));
            }
        }
        best.map(|(_, ix)| ix)
    }

    fn mouse_move(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        let (_, at) = self.local(event.position);
        self.pointer = Some(event.position);
        if event.pressed_button != Some(MouseButton::Left) {
            if self.drag.is_some() {
                self.end_drag(cx);
            }
            if self.update_hover() {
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
            Some(Drag::Minimap) => self.minimap_to(event.position),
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
            self.glide = None;
            self.pan = self.pan + delta;
            self.fit_pending = false;
            cx.notify();
        }
    }

    /// What stands out: the table held, else the one selected, else the
    /// one hovered, with its links and the tables they join; else the
    /// link hovered and its two tables.
    fn focused(&self) -> Focused {
        let table = match &self.drag {
            Some(Drag::Card { table, .. }) => Some(*table),
            _ => self.selected.or(self.hovered),
        };
        let links: BTreeSet<usize> = match (table, self.hovered_link) {
            (Some(t), _) => self.diagram.links.iter().enumerate().filter(|(_, l)| l.from == t || l.to == t).map(|(ix, _)| ix).collect(),
            (None, Some(link)) => BTreeSet::from([link]),
            (None, None) => BTreeSet::new(),
        };
        let mut cards = BTreeSet::new();
        let mut ends = Vec::new();
        for link in links.iter().map(|&ix| &self.diagram.links[ix]) {
            cards.extend([link.from, link.to]);
            ends.extend(link.from_columns.iter().map(|&c| (link.from, c)));
            ends.extend(link.to_columns.iter().map(|&c| (link.to, c)));
        }
        Focused { active: table, cards: (!links.is_empty()).then_some(cards), ends, links }
    }

    /// What the hover label says: a link's columns, or a table's name when
    /// it is too small to read.
    fn hover_label(&self) -> Option<(String, Option<String>)> {
        if self.drag.is_some() || self.pointer.is_none() {
            return None;
        }
        let d = &self.diagram;
        if let Some(ix) = self.hovered_link {
            let link = &d.links[ix];
            let columns = |t: usize, cs: &[usize]| {
                let names: Vec<&str> = cs.iter().map(|&c| d.tables[t].columns[c].name.as_str()).collect();
                if names.len() == 1 { names[0].to_string() } else { format!("({})", names.join(", ")) }
            };
            let text = format!(
                "{}.{} → {}.{}",
                d.tables[link.from].info.name,
                columns(link.from, &link.from_columns),
                d.tables[link.to].info.name,
                columns(link.to, &link.to_columns),
            );
            return Some((text, link.optional.then(|| "optional".to_string())));
        }
        let ix = self.hovered.filter(|_| self.zoom < READABLE_NAMES)?;
        let table = &d.tables[ix];
        let count = table.columns.len();
        Some((table.info.name.clone(), Some(format!("{count} column{}", super::plural(count)))))
    }

    /// The minimap's size, when some of the diagram is out of view.
    fn minimap_size(&self) -> Option<Size<Pixels>> {
        let (x1, y1, x2, y2) = tm_diagram::bounds(&self.diagram, &self.positions)?;
        let size = self.viewport.get().size;
        let (vx, vy) = (-f32::from(self.pan.x) / self.zoom, -f32::from(self.pan.y) / self.zoom);
        let (vw, vh) = (f32::from(size.width) / self.zoom, f32::from(size.height) / self.zoom);
        if x1 >= vx && y1 >= vy && x2 <= vx + vw && y2 <= vy + vh {
            return None;
        }
        let height = (MINIMAP_WIDTH * (y2 - y1) / (x2 - x1)).clamp(70., 150.);
        Some(gpui_kit::size(px(MINIMAP_WIDTH), px(height)))
    }

    /// How the minimap draws the diagram: its scale, and where the
    /// diagram's origin falls from the minimap's top left.
    fn minimap_scale(&self, size: Size<Pixels>) -> Option<(f32, (f32, f32))> {
        let (x1, y1, x2, y2) = tm_diagram::bounds(&self.diagram, &self.positions)?;
        let pad = 8.;
        let (w, h) = (f32::from(size.width) - 2. * pad, f32::from(size.height) - 2. * pad);
        let scale = (w / (x2 - x1)).min(h / (y2 - y1));
        let x = pad + (w - (x2 - x1) * scale) / 2. - x1 * scale;
        let y = pad + (h - (y2 - y1) * scale) / 2. - y1 * scale;
        Some((scale, (x, y)))
    }

    /// Bring the diagram point under `position`, in the minimap, to the
    /// view's middle.
    fn minimap_to(&mut self, position: Point<Pixels>) {
        let bounds = self.minimap.get();
        let Some((scale, (x, y))) = self.minimap_scale(bounds.size) else {
            return;
        };
        let local = position - bounds.origin;
        self.glide = None;
        self.place_view(((f32::from(local.x) - x) / scale, (f32::from(local.y) - y) / scale), self.zoom);
        self.fit_pending = false;
    }

    /// The minimap: every card a block, the focused ones in the accent,
    /// and the view a frame. Click or drag in it to move the view.
    fn render_minimap(&self, size: Size<Pixels>, focused: &Focused, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let Some((scale, (ox, oy))) = self.minimap_scale(size) else {
            return div().into_any_element();
        };
        let to_map = |x: f32, y: f32, w: f32, h: f32| {
            Bounds::new(point(px(x * scale + ox), px(y * scale + oy)), gpui_kit::size(px(w * scale), px(h * scale)))
        };
        let blocks: Vec<(Bounds<Pixels>, Hsla)> = self
            .diagram
            .tables
            .iter()
            .zip(&self.positions)
            .enumerate()
            .map(|(ix, (table, &(x, y)))| {
                let color = if focused.active == Some(ix) {
                    theme.primary
                } else if focused.cards.as_ref().is_some_and(|c| c.contains(&ix)) {
                    theme.primary.opacity(0.45)
                } else {
                    theme.muted_foreground.opacity(0.3)
                };
                (to_map(x, y, table.width, table.height()), color)
            })
            .collect();
        let view = self.viewport.get().size;
        let frame = to_map(
            -f32::from(self.pan.x) / self.zoom,
            -f32::from(self.pan.y) / self.zoom,
            f32::from(view.width) / self.zoom,
            f32::from(view.height) / self.zoom,
        );
        let (accent, minimap) = (theme.primary, self.minimap.clone());
        div()
            .id("diagram-minimap")
            .absolute()
            .right(px(12.))
            .bottom(px(12.))
            .w(size.width)
            .h(size.height)
            .overflow_hidden()
            .rounded_md()
            .border_1()
            .border_color(theme.border)
            .bg(theme.background)
            .shadow_md()
            .child(
                canvas(
                    move |bounds, _, _| minimap.set(bounds),
                    move |bounds, _, window, _| {
                        window.paint_layer(|window| {
                            for (block, color) in &blocks {
                                window.paint_quad(fill(*block + bounds.origin, *color));
                            }
                            let frame = quad(frame + bounds.origin, px(2.), accent.opacity(0.08), px(1.5), accent, BorderStyle::Solid);
                            window.paint_quad(frame);
                        });
                    },
                )
                .size_full(),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    this.drag = Some(Drag::Minimap);
                    this.minimap_to(event.position);
                    cx.notify();
                }),
            )
            .into_any_element()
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
                    .child(super::system::pick(
                        "Drag to move · pinch or ⌘-scroll to zoom · double-click to open",
                        "Drag to move · pinch or Ctrl-scroll to zoom · double-click to open",
                    )),
            )
            .child(
                Button::new("diagram-export")
                    .ghost()
                    .small()
                    .icon(IconName::Upload)
                    .tooltip("Export the diagram as a picture")
                    .disabled(self.loading.is_some() || tables == 0)
                    .dropdown_menu({
                        let view = cx.entity().downgrade();
                        move |menu, _, _| {
                            [(Picture::Png, "Export as PNG…"), (Picture::Svg, "Export as SVG…")].into_iter().fold(
                                menu,
                                |menu, (picture, label)| {
                                    let view = view.clone();
                                    menu.item(PopupMenuItem::new(label).on_click(move |_, window, cx| {
                                        view.update(cx, |this, cx| this.export(picture, window, cx)).ok();
                                    }))
                                },
                            )
                        }
                    }),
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
                    .tooltip_with_action("Zoom out", &ZoomOut, Some("Diagram"))
                    .on_click(cx.listener(|this, _, _, cx| this.zoom_by(1. / 1.25, cx))),
            )
            .child(
                Button::new("diagram-zoom")
                    .ghost()
                    .small()
                    .label(format!("{:.0}%", self.zoom * 100.))
                    .tooltip_with_action("Actual size", &ActualSize, Some("Diagram"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        let (middle, _) = this.target();
                        this.glide_to(middle, 1., cx);
                    })),
            )
            .child(
                Button::new("diagram-zoom-in")
                    .ghost()
                    .small()
                    .icon(IconName::Plus)
                    .tooltip_with_action("Zoom in", &ZoomIn, Some("Diagram"))
                    .on_click(cx.listener(|this, _, _, cx| this.zoom_by(1.25, cx))),
            )
            .child(
                Button::new("diagram-fit")
                    .ghost()
                    .small()
                    .icon(IconName::Maximize)
                    .tooltip_with_action("Fit to the window", &ZoomToFit, Some("Diagram"))
                    .on_click(cx.listener(|this, _, _, cx| this.fit(cx))),
            )
    }

    /// Cut each card's text to fit, once per diagram and font.
    fn measure_texts(&mut self, cx: &App) {
        let family = cx.theme().font_family.clone();
        if self.texts.len() == self.diagram.tables.len() && self.texts_font == family {
            return;
        }
        let text_system = cx.text_system().clone();
        let regular = font(family.clone());
        let semibold = Font { weight: FontWeight::SEMIBOLD, ..regular.clone() };
        let medium = Font { weight: FontWeight::MEDIUM, ..regular.clone() };
        let width_of = |text: &str, font: &Font, size: f32| -> f32 {
            let id = text_system.resolve_font(font);
            text.chars().map(|c| text_system.advance(id, px(size), c).map(|a| f32::from(a.width)).unwrap_or(0.)).sum()
        };
        let fit = |text: &str, font: &Font, size: f32, room: f32| -> (SharedString, f32) {
            let width = width_of(text, font, size);
            if width <= room {
                return (SharedString::from(text.to_string()), width);
            }
            let run = TextRun {
                len: text.len(),
                font: font.clone(),
                color: Hsla::default(),
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            let mut wrapper = text_system.line_wrapper(font.clone(), px(size));
            let (cut, _) = wrapper.truncate_line(text.to_string().into(), px(room.max(0.)), "…", &[run], TruncateFrom::End);
            (cut, room)
        };
        self.texts = self
            .diagram
            .tables
            .iter()
            .map(|table| {
                let w = table.width;
                let (name, name_width) = fit(&table.info.name, &semibold, NAME_SIZE, w - 2. * PAD - NAME_SIZE - GAP);
                let rows = table
                    .columns
                    .iter()
                    .map(|c| {
                        let (data_type, type_width) = fit(&c.data_type.to_lowercase(), &regular, TYPE_SIZE, w * 0.45);
                        let room = w - 2. * PAD - ICON - 2. * GAP - type_width;
                        let (name, name_width) = fit(&c.name, if c.primary_key { &medium } else { &regular }, COLUMN_SIZE, room);
                        RowText { name, name_width, data_type, type_width, primary_key: c.primary_key, foreign_key: c.foreign_key }
                    })
                    .collect();
                Rc::new(CardText { name, name_width, rows })
            })
            .collect();
        self.texts_font = family;
    }

    /// The cards in view, bottom first; those not focused dimmed, when
    /// something is.
    fn cards(&self, focused: &Focused) -> Vec<CardPaint> {
        let z = self.zoom;
        let size = self.viewport.get().size;
        // Before the first frame the view's size is unknown: draw them all.
        let (vw, vh) = if size.width > px(0.) { (f32::from(size.width), f32::from(size.height)) } else { (f32::MAX, f32::MAX) };
        self.order
            .iter()
            .filter_map(|&ix| {
                let table = &self.diagram.tables[ix];
                let (x, y) = self.positions[ix];
                let at = point(self.pan.x + px(x * z), self.pan.y + px(y * z));
                let (width, height) = (table.width, table.height());
                let (sx, sy) = (f32::from(at.x), f32::from(at.y));
                if sx > vw || sy > vh || sx + width * z < 0. || sy + height * z < 0. {
                    return None;
                }
                Some(CardPaint {
                    text: self.texts.get(ix)?.clone(),
                    at,
                    width,
                    height,
                    active: focused.active == Some(ix),
                    dim: focused.cards.as_ref().is_some_and(|r| !r.contains(&ix)),
                    linked: focused.ends.iter().filter(|(t, _)| *t == ix).map(|(_, c)| *c).collect(),
                })
            })
            .collect()
    }

    /// The links, as the canvas draws them: in the view's points, each end
    /// with the side it leaves from.
    fn edges(&self, focused: &Focused) -> Vec<Edge> {
        let z = self.zoom;
        let at = |(x, y, side): (f32, f32, f32)| (point(self.pan.x + px(x * z), self.pan.y + px(y * z)), side);
        self.diagram
            .links
            .iter()
            .enumerate()
            .map(|(ix, link)| {
                let (from, to) = self.diagram.route(link, &self.positions);
                let lit = focused.links.contains(&ix);
                Edge { from: at(from), to: at(to), lit, dim: !focused.links.is_empty() && !lit, optional: link.optional }
            })
            .collect()
    }
}

/// What a diagram is saved as.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Picture {
    Png,
    Svg,
}

impl Picture {
    /// The kind a file's extension names; SVG unless it says PNG.
    pub fn of(path: &std::path::Path) -> Picture {
        match path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase).as_deref() {
            Some("png") => Picture::Png,
            _ => Picture::Svg,
        }
    }
}

impl DiagramTab {
    /// Ask where, then save the diagram as a picture.
    fn export(&mut self, picture: Picture, window: &mut Window, cx: &mut Context<Self>) {
        let extension = if picture == Picture::Png { "png" } else { "svg" };
        let name = format!("{} diagram.{extension}", self.schema_label(&self.schema));
        let path = cx.prompt_for_new_path(&super::export::dirs_downloads(), Some(&name));
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(path))) = path.await else {
                return;
            };
            this.update_in(cx, |this, window, cx| this.export_to(picture, path, window, cx)).ok();
        })
        .detach();
    }

    /// Save the diagram to `path`: its SVG, or that drawn as a PNG.
    pub fn export_to(&mut self, picture: Picture, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let Some(svg) = self.svg(cx) else {
            window.push_toast(Toast::warning("The diagram isn't drawn yet"), cx);
            return;
        };
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let task = cx.background_spawn(async move {
            let bytes = match picture {
                Picture::Svg => svg.into_bytes(),
                Picture::Png => tm_diagram::png(&svg)?,
            };
            std::fs::write(&path, bytes).map_err(|e| e.to_string())
        });
        cx.spawn_in(window, async move |_, cx| {
            let result = task.await;
            cx.update(|window, cx| {
                let toast = match result {
                    Ok(()) => Toast::success(format!("Saved the diagram as {name}")),
                    Err(e) => Toast::error(format!("Couldn't save the diagram: {e}")),
                };
                window.push_toast(toast, cx);
            })
            .ok();
        })
        .detach();
    }

    /// The diagram as SVG, as the board draws it at 100% with nothing
    /// selected; `None` before it's read and measured.
    fn svg(&self, cx: &App) -> Option<String> {
        let tables = &self.diagram.tables;
        if self.loading.is_some() || tables.is_empty() || self.texts.len() != tables.len() {
            return None;
        }
        let palette = Palette::of(cx);
        let lines: Vec<(Curve, bool)> = self
            .diagram
            .links
            .iter()
            .map(|link| {
                let ((fx, fy, fs), (tx, ty, ts)) = self.diagram.route(link, &self.positions);
                (curve((point(px(fx), px(fy)), fs), (point(px(tx), px(ty)), ts), 1.), link.optional)
            })
            .collect();
        // The box around the cards and the links (a curve stays within its
        // control points), with room for the links' marks.
        let (mut x1, mut y1, mut x2, mut y2) = tm_diagram::bounds(&self.diagram, &self.positions)?;
        for (line, _) in &lines {
            for p in [line.from, line.out, line.pull_out, line.pull_in, line.into, line.to] {
                let (x, y) = (f32::from(p.x), f32::from(p.y));
                (x1, y1, x2, y2) = (x1.min(x), y1.min(y), x2.max(x), y2.max(y));
            }
        }
        const MARGIN: f32 = 32.;
        let (dx, dy) = (MARGIN - x1, MARGIN - y1);
        let (width, height) = ((x2 - x1 + 2. * MARGIN).ceil(), (y2 - y1 + 2. * MARGIN).ceil());
        let at = |p: Point<Pixels>| format!("{:.1} {:.1}", f32::from(p.x) + dx, f32::from(p.y) + dy);

        let family = &self.texts_font;
        let mut families = String::new();
        if !family.starts_with('.') {
            families.push_str(&format!("'{}', ", escape(family)));
        }
        families.push_str("-apple-system, 'SF Pro Text', 'Helvetica Neue', Helvetica, Arial, sans-serif");
        let mut svg = String::new();
        let _ = writeln!(
            svg,
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{height}" viewBox="0 0 {width} {height}" font-family="{families}">"#
        );
        svg.push_str(concat!(
            r#"<defs><filter id="shadow" x="-10%" y="-10%" width="120%" height="120%">"#,
            r##"<feDropShadow dx="0" dy="1" stdDeviation="1.5" flood-color="#000000" flood-opacity="0.08"/></filter></defs>"##,
            "\n"
        ));
        let _ = writeln!(svg, r#"<rect width="100%" height="100%" {}/>"#, paint("fill", palette.board));

        // The links, under the cards: as paint_edges draws them at 100%.
        let _ = writeln!(
            svg,
            r#"<g fill="none" {} stroke-width="1.25" stroke-linecap="round" stroke-linejoin="round">"#,
            paint("stroke", link_color(cx))
        );
        for (line, optional) in &lines {
            let (from, to) = (line.from, line.to);
            let fs = if line.out.x > from.x { 1. } else { -1. };
            let ts = if line.into.x > to.x { 1. } else { -1. };
            let p = |x: Pixels, y: Pixels| at(point(x, y));
            let (toe, bar) = (px(6.), |x: f32| p(to.x + px(x * ts), to.y - px(6.)) + " L" + &p(to.x + px(x * ts), to.y + px(6.)));
            let mut d = format!(
                "M{} L{} C{} {} {} L{} M{} L{} L{} M{}",
                at(from),
                at(line.out),
                at(line.pull_out),
                at(line.pull_in),
                at(line.into),
                at(to),
                p(from.x, from.y - toe),
                p(from.x + px(12. * fs), from.y),
                p(from.x, from.y + toe),
                bar(7.),
            );
            if !optional {
                d.push_str(&format!(" M{}", bar(11.)));
            }
            let _ = write!(svg, r#"<path d="{d}"/>"#);
            if *optional {
                let (cx, cy) = (f32::from(to.x) + 15. * ts + dx, f32::from(to.y) + dy);
                let _ = write!(svg, r#"<circle cx="{cx:.1}" cy="{cy:.1}" r="3.5"/>"#);
            }
            svg.push('\n');
        }
        svg.push_str("</g>\n");

        // The cards, in drawing order: as paint_card draws them.
        let icons: HashMap<IconName, Option<(String, String)>> = [IconName::Table, IconName::KeyRound, IconName::Link]
            .into_iter()
            .map(|icon| (icon.clone(), icon_parts(&icon.path(), cx)))
            .collect();
        let icon = |svg: &mut String, name: IconName, x: f32, y: f32, side: f32, color: Hsla| {
            if let Some(Some((attributes, inner))) = icons.get(&name) {
                let (hex, alpha) = css(color);
                let _ = write!(
                    svg,
                    r#"<svg x="{x:.1}" y="{y:.1}" width="{side}" height="{side}" color="{hex}" opacity="{alpha:.3}"{attributes}>{inner}</svg>"#
                );
            }
        };
        let text = |svg: &mut String, value: &str, x: f32, middle: f32, size: f32, weight: u16, color: Hsla, end: bool| {
            // The baseline that centres lower-case and capitals alike.
            let y = middle + size * 0.36;
            let anchor = if end { r#" text-anchor="end""# } else { "" };
            let _ = write!(
                svg,
                r#"<text x="{x:.1}" y="{y:.1}" font-size="{size}" font-weight="{weight}" {}{anchor}>{}</text>"#,
                paint("fill", color),
                escape(value)
            );
        };
        for &ix in &self.order {
            let (table, card) = (&tables[ix], &self.texts[ix]);
            let (x, y) = (self.positions[ix].0 + dx, self.positions[ix].1 + dy);
            let (w, h) = (table.width, table.height());
            let _ = write!(
                svg,
                r#"<g><rect x="{:.1}" y="{:.1}" width="{:.1}" height="{:.1}" rx="7.5" {} {} filter="url(#shadow)"/>"#,
                x + 0.5,
                y + 0.5,
                w - 1.,
                h - 1.,
                paint("fill", palette.background),
                paint("stroke", palette.border)
            );
            // The title bar inside the border, its top corners rounded.
            let _ = write!(
                svg,
                r#"<path d="M{l:.1} {b:.1} V{t2:.1} A7 7 0 0 1 {l2:.1} {t:.1} H{r2:.1} A7 7 0 0 1 {r:.1} {t2:.1} V{b:.1} Z" {}/>"#,
                paint("fill", palette.header),
                l = x + 1.,
                r = x + w - 1.,
                l2 = x + 8.,
                r2 = x + w - 8.,
                t = y + 1.,
                t2 = y + 8.,
                b = y + HEADER,
            );
            let _ = write!(
                svg,
                r#"<path d="M{:.1} {:.1} H{:.1}" {}/>"#,
                x + 1.,
                y + HEADER - 0.5,
                x + w - 1.,
                paint("stroke", palette.border)
            );
            icon(&mut svg, IconName::Table, x + PAD, y + (HEADER - NAME_SIZE) / 2., NAME_SIZE, palette.primary);
            let name_x = x + PAD + NAME_SIZE + GAP;
            text(&mut svg, &card.name, name_x, y + HEADER / 2., NAME_SIZE, 600, palette.foreground, false);
            for (row_ix, row) in card.rows.iter().enumerate() {
                let middle = y + HEADER + ROW * row_ix as f32 + ROW / 2.;
                let (side, icon_x) = (11., x + PAD + 0.5);
                if row.primary_key {
                    icon(&mut svg, IconName::KeyRound, icon_x, middle - side / 2., side, palette.key);
                } else if row.foreign_key {
                    icon(&mut svg, IconName::Link, icon_x, middle - side / 2., side, palette.primary);
                }
                let weight = if row.primary_key { 500 } else { 400 };
                text(&mut svg, &row.name, x + PAD + ICON + GAP, middle, COLUMN_SIZE, weight, palette.foreground, false);
                text(&mut svg, &row.data_type, x + w - PAD, middle, TYPE_SIZE, 400, palette.muted, true);
            }
            svg.push_str("</g>\n");
        }
        svg.push_str("</svg>\n");
        Some(svg)
    }
}

/// The links' colour.
fn link_color(cx: &App) -> Hsla {
    cx.theme().muted_foreground.opacity(0.6)
}

/// A colour as `#rrggbb`, and its opacity.
fn css(color: Hsla) -> (String, f32) {
    let rgba = Rgba::from(color);
    let byte = |v: f32| (v.clamp(0., 1.) * 255.).round() as u8;
    (format!("#{:02x}{:02x}{:02x}", byte(rgba.r), byte(rgba.g), byte(rgba.b)), rgba.a)
}

/// `fill` or `stroke` in `color`, with its opacity when not opaque.
fn paint(attribute: &str, color: Hsla) -> String {
    let (hex, alpha) = css(color);
    if alpha < 0.999 { format!(r#"{attribute}="{hex}" {attribute}-opacity="{alpha:.3}""#) } else { format!(r#"{attribute}="{hex}""#) }
}

/// Text made safe for XML.
fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&apos;")
}

/// An icon's SVG, from the app's assets, as the attributes of its outer
/// element (less its size) and what's inside it, to draw it anywhere.
fn icon_parts(path: &str, cx: &App) -> Option<(String, String)> {
    let bytes = cx.asset_source().load(path).ok()??;
    let source = std::str::from_utf8(&bytes).ok()?;
    let start = source.find("<svg")?;
    let open_end = start + source[start..].find('>')?;
    let close = source.rfind("</svg>")?;
    let mut attributes = String::new();
    let mut rest = source[start + 4..open_end].trim_end_matches('/');
    while let Some(eq) = rest.find("=\"") {
        let name = rest[..eq].trim();
        let after = &rest[eq + 2..];
        let quote = after.find('"')?;
        if !matches!(name, "xmlns" | "width" | "height" | "class" | "x" | "y") {
            let _ = write!(attributes, r#" {name}="{}""#, &after[..quote]);
        }
        rest = &after[quote + 1..];
    }
    Some((attributes, source[open_end + 1..close].trim().to_string()))
}

/// What stands out, and what is dimmed.
#[derive(Default)]
struct Focused {
    /// The table drawn as selected.
    active: Option<usize>,
    /// The links lit; the others are dimmed, when there are any.
    links: BTreeSet<usize>,
    /// The cards those links join; the others are dimmed. `None`: none is.
    cards: Option<BTreeSet<usize>>,
    /// Their columns at either end, tinted.
    ends: Vec<(usize, usize)>,
}

/// A link's line in the view, as drawn: from its many end straight out,
/// a curve, then straight into its one end.
struct Curve {
    from: Point<Pixels>,
    out: Point<Pixels>,
    pull_out: Point<Pixels>,
    pull_in: Point<Pixels>,
    into: Point<Pixels>,
    to: Point<Pixels>,
}

impl Curve {
    /// Along the line, the curve in `steps` straight pieces.
    fn points(&self, steps: usize) -> Vec<Point<Pixels>> {
        let mut points = vec![self.from, self.out];
        for i in 1..steps {
            let t = i as f32 / steps as f32;
            let u = 1. - t;
            let mix = |a: Pixels, b: Pixels, c: Pixels, d: Pixels| a * (u * u * u) + b * (3. * u * u * t) + c * (3. * u * t * t) + d * (t * t * t);
            let (a, b, c, d) = (self.out, self.pull_out, self.pull_in, self.into);
            points.push(point(mix(a.x, b.x, c.x, d.x), mix(a.y, b.y, c.y, d.y)));
        }
        points.extend([self.into, self.to]);
        points
    }
}

/// How much the ends' marks scale: legible zoomed out, not heavy zoomed in.
fn mark_scale(zoom: f32) -> f32 {
    zoom.clamp(0.8, 1.25)
}

/// The line between two ends, each with the side it leaves from.
fn curve((from, fs): (Point<Pixels>, f32), (to, ts): (Point<Pixels>, f32), zoom: f32) -> Curve {
    let z = |v: f32| px(v * mark_scale(zoom));
    let stub = z(16.);
    let out = point(from.x + stub * fs, from.y);
    let into = point(to.x + stub * ts, to.y);
    let reach = ((into.x - out.x).abs() / 2.).max(z(50.)) + if fs == ts { (into.y - out.y).abs() * 0.15 } else { px(0.) };
    Curve {
        from,
        out,
        pull_out: point(out.x + reach * fs, out.y),
        pull_in: point(into.x + reach * ts, into.y),
        into,
        to,
    }
}

/// How far a point is from the segment between `a` and `b`.
fn to_segment((x, y): (f32, f32), a: Point<Pixels>, b: Point<Pixels>) -> f32 {
    let (ax, ay, bx, by) = (f32::from(a.x), f32::from(a.y), f32::from(b.x), f32::from(b.y));
    let (dx, dy) = (bx - ax, by - ay);
    let length = dx * dx + dy * dy;
    let t = if length > 0. { (((x - ax) * dx + (y - ay) * dy) / length).clamp(0., 1.) } else { 0. };
    ((x - ax - t * dx).powi(2) + (y - ay - t * dy).powi(2)).sqrt()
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
fn paint_edges(view: Bounds<Pixels>, edges: &[Edge], zoom: f32, colors: (Hsla, Hsla, Hsla), window: &mut Window) {
    let origin = view.origin;
    let (normal, lit, dim) = colors;
    let z = |v: f32| px(v * mark_scale(zoom));
    // One path for each look, the lit links last, on top: a few hundred
    // paths are each tessellated and placed, one path of many lines once.
    let mut paths = [PathBuilder::stroke(px(1.25)), PathBuilder::stroke(px(1.25)), PathBuilder::stroke(px(2.))];
    let mut used = [false; 3];
    for edge in edges {
        let (fs, ts) = (edge.from.1, edge.to.1);
        let line = curve((origin + edge.from.0, fs), (origin + edge.to.0, ts), zoom);
        let (from, to) = (line.from, line.to);
        // The curve stays within its ends and control points.
        let xs = [from.x, to.x, line.pull_out.x, line.pull_in.x];
        let (low, high) = (from.y.min(to.y), from.y.max(to.y));
        let (left, right) = (xs.iter().copied().fold(from.x, Pixels::min), xs.iter().copied().fold(from.x, Pixels::max));
        if right < view.left() || left > view.right() || high + z(8.) < view.top() || low - z(8.) > view.bottom() {
            continue;
        }
        let look = if edge.lit { 2 } else if edge.dim { 0 } else { 1 };
        used[look] = true;
        let path = &mut paths[look];
        path.move_to(from);
        path.line_to(line.out);
        path.cubic_bezier_to(line.into, line.pull_out, line.pull_in);
        path.line_to(to);
        // Many: the fork's toes on the card's edge.
        let toe = z(6.);
        let heel = point(from.x + z(12.) * fs, from.y);
        path.move_to(point(from.x, from.y - toe));
        path.line_to(heel);
        path.line_to(point(from.x, from.y + toe));
        // One: a bar, then a second bar or, when optional, a ring.
        let bar = |path: &mut PathBuilder, at: Pixels| {
            path.move_to(point(to.x + at * ts, to.y - toe));
            path.line_to(point(to.x + at * ts, to.y + toe));
        };
        bar(path, z(7.));
        if edge.optional {
            let (cx, r) = (to.x + z(15.) * ts, z(3.5));
            let ring: Vec<Point<Pixels>> = (0..=12)
                .map(|i| {
                    let t = i as f32 / 12. * std::f32::consts::TAU;
                    point(cx + r * t.cos(), to.y + r * t.sin())
                })
                .collect();
            path.add_polygon(&ring, true);
        } else {
            bar(path, z(11.));
        }
    }
    for ((path, used), color) in paths.into_iter().zip(used).zip([dim, normal, lit]) {
        if let (true, Ok(path)) = (used, path.build()) {
            window.paint_path(path, color);
        }
    }
}

/// The card fonts: regular, medium (keys) and semibold (names).
struct Fonts {
    regular: Font,
    medium: Font,
    semibold: Font,
}

impl Fonts {
    fn new(family: SharedString) -> Self {
        let regular = font(family);
        Self {
            medium: Font { weight: FontWeight::MEDIUM, ..regular.clone() },
            semibold: Font { weight: FontWeight::SEMIBOLD, ..regular.clone() },
            regular,
        }
    }
}

/// One line of text, its left edge at `x`, centred in a band `height` tall
/// from `top`; or, right-aligned, its right edge at `x`.
#[allow(clippy::too_many_arguments)]
fn paint_text(
    text: &SharedString,
    font: &Font,
    size: Pixels,
    color: Hsla,
    (x, top, height): (Pixels, Pixels, Pixels),
    right: bool,
    window: &mut Window,
    cx: &mut App,
) {
    let run = TextRun {
        len: text.len(),
        font: font.clone(),
        color,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let line = window.text_system().shape_line(text.clone(), size, &[run], None);
    let x = if right { x - line.width } else { x };
    line.paint(point(x, top), height, TextAlign::Left, None, window, cx).ok();
}

/// A bar standing for text too small to read.
fn paint_bar(x: Pixels, middle: Pixels, width: Pixels, height: Pixels, color: Hsla, window: &mut Window) {
    let bounds = Bounds::new(point(x, middle - height / 2.), size(width, height));
    window.paint_quad(quad(bounds, height / 2., color, px(0.), transparent_black(), BorderStyle::Solid));
}

/// A card: its shadow, body, title bar, rows, and border on top.
fn paint_card(
    card: &CardPaint,
    origin: Point<Pixels>,
    zoom: f32,
    palette: &Palette,
    fonts: &Fonts,
    window: &mut Window,
    cx: &mut App,
) {
    let s = |v: f32| px(v * zoom);
    let corner = origin + card.at;
    let (left, top, width) = (corner.x, corner.y, s(card.width));
    let right = left + width;
    let bounds = Bounds::new(corner, size(width, s(card.height)));
    let radius = s(8.);
    if !card.dim && zoom >= READABLE_NAMES {
        let shadow = BoxShadow {
            color: hsla(0., 0., 0., 0.08),
            offset: point(px(0.), s(1.)),
            blur_radius: s(3.),
            spread_radius: px(0.),
            inset: false,
        };
        window.paint_drop_shadows(bounds, Corners::all(radius), &[shadow]);
    }
    // The body with its border, and inside it the title bar with its rule:
    // two quads.
    let border = if card.active { palette.primary } else { palette.border };
    window.paint_quad(quad(bounds, radius, palette.background, px(1.), border, BorderStyle::Solid));
    let header = Bounds::new(corner + point(px(1.), px(1.)), size(width - px(2.), s(HEADER) - px(1.)));
    let inner = (radius - px(1.)).max(px(0.));
    let rounded_top = Corners { top_left: inner, top_right: inner, bottom_left: px(0.), bottom_right: px(0.) };
    let header_color = if card.active { palette.active_header } else { palette.header };
    let rule = Edges { top: px(0.), right: px(0.), bottom: px(1.), left: px(0.) };
    window.paint_quad(quad(header, rounded_top, header_color, rule, palette.border, BorderStyle::Solid));
    for &row in &card.linked {
        let band = Bounds::new(point(left + px(1.), top + s(HEADER + ROW * row as f32)), size(width - px(2.), s(ROW)));
        window.paint_quad(fill(band, palette.primary.opacity(0.1)));
    }
    let icon = |path: SharedString, at: Point<Pixels>, side: Pixels, color: Hsla, window: &mut Window, cx: &mut App| {
        window.paint_svg(Bounds::new(at, size(side, side)), path, None, TransformationMatrix::unit(), color, cx).ok();
    };
    // The title bar.
    let text = &card.text;
    let name_x = left + s(PAD + NAME_SIZE + GAP);
    if zoom >= READABLE_NAMES {
        let side = s(NAME_SIZE);
        icon(IconName::Table.path(), point(left + s(PAD), top + (s(HEADER) - side) / 2.), side, palette.primary, window, cx);
        paint_text(&text.name, &fonts.semibold, s(NAME_SIZE), palette.foreground, (name_x, top, s(HEADER)), false, window, cx);
    } else {
        let bar = s(text.name_width).min(right - s(PAD) - name_x);
        paint_bar(left + s(PAD), top + s(HEADER / 2.), bar + s(NAME_SIZE + GAP), s(9.), palette.foreground.opacity(0.3), window);
    }
    // The rows.
    let readable = zoom >= READABLE_ROWS;
    for (ix, row) in text.rows.iter().enumerate() {
        let row_top = top + s(HEADER + ROW * ix as f32);
        let middle = row_top + s(ROW / 2.);
        let name_x = left + s(PAD + ICON + GAP);
        if readable {
            let side = s(11.);
            let at = point(left + s(PAD + 0.5), middle - side / 2.);
            if row.primary_key {
                icon(IconName::KeyRound.path(), at, side, palette.key, window, cx);
            } else if row.foreign_key {
                icon(IconName::Link.path(), at, side, palette.primary, window, cx);
            }
            let font = if row.primary_key { &fonts.medium } else { &fonts.regular };
            let band = |x: Pixels| (x, row_top, s(ROW));
            paint_text(&row.name, font, s(COLUMN_SIZE), palette.foreground, band(name_x), false, window, cx);
            let (muted, at) = (palette.muted, band(right - s(PAD)));
            paint_text(&row.data_type, &fonts.regular, s(TYPE_SIZE), muted, at, true, window, cx);
        } else {
            let color = if row.primary_key {
                palette.key.opacity(0.55)
            } else if row.foreign_key {
                palette.primary.opacity(0.4)
            } else {
                palette.foreground.opacity(0.2)
            };
            let bar = s(7.);
            paint_bar(left + s(PAD), middle, s(ICON + GAP) + s(row.name_width), bar, color, window);
            paint_bar(right - s(PAD + row.type_width), middle, s(row.type_width), bar, palette.muted.opacity(0.18), window);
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
        self.measure_texts(cx);
        self.advance_glide(window);
        if self.fit_pending && self.loading.is_none() && !self.diagram.tables.is_empty() {
            if self.viewport.get().size.width > px(0.) {
                self.fit(cx);
            } else {
                window.request_animation_frame();
            }
        }
        if self.loading.is_none() {
            // The view may have moved under a still pointer.
            self.update_hover();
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
            let focused = self.focused();
            let cards = self.cards(&focused);
            let palette = Palette::of(cx);
            let faded = palette.faded();
            let fonts = Fonts::new(self.texts_font.clone());
            // The focused table's links go over the dimmed cards and under
            // the cards they join.
            let (lit_edges, edges): (Vec<Edge>, Vec<Edge>) = self.edges(&focused).into_iter().partition(|e| e.lit);
            let (dimmed, cards): (Vec<CardPaint>, Vec<CardPaint>) = cards.into_iter().partition(|c| c.dim);
            let viewport = self.viewport.clone();
            let (pan, zoom) = (self.pan, self.zoom);
            let colors = (link_color(cx), theme.primary, theme.muted_foreground.opacity(0.18));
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
                        move |bounds, _, window, cx| {
                            // Each card, and the dots, as a layer: placed among
                            // what overlaps it once, not shape by shape.
                            window.paint_layer(|window| paint_dots(bounds, pan, zoom, dots, window));
                            paint_edges(bounds, &edges, zoom, colors, window);
                            for card in &dimmed {
                                window.paint_layer(|window| paint_card(card, bounds.origin, zoom, &faded, &fonts, window, cx));
                            }
                            paint_edges(bounds, &lit_edges, zoom, colors, window);
                            for card in &cards {
                                window.paint_layer(|window| paint_card(card, bounds.origin, zoom, &palette, &fonts, window, cx));
                            }
                        },
                    )
                    .absolute()
                    .size_full(),
                )
                .map(|this| match self.minimap_size() {
                    Some(size) => this.child(self.render_minimap(size, &focused, cx)),
                    None => {
                        self.minimap.set(Bounds::default());
                        this
                    }
                })
                .when_some(self.hover_label(), |this, (text, note)| {
                    // Beside the pointer, turned back from the view's far edges.
                    let size = self.viewport.get().size;
                    let at = self.label_at;
                    let (flip_x, flip_y) = (at.x > size.width * 0.65, at.y > size.height - px(60.));
                    this.child(
                        h_flex()
                            .absolute()
                            .map(|this| if flip_x { this.right(size.width - at.x + px(12.)) } else { this.left(at.x + px(14.)) })
                            .map(|this| if flip_y { this.bottom(size.height - at.y + px(10.)) } else { this.top(at.y + px(18.)) })
                            .gap_2()
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .border_1()
                            .border_color(theme.border)
                            .bg(theme.popover)
                            .shadow_md()
                            .text_xs()
                            .text_color(theme.popover_foreground)
                            .whitespace_nowrap()
                            .child(text)
                            .when_some(note, |this, note| this.child(div().text_color(theme.muted_foreground).child(note))),
                    )
                })
                .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                    if !*hovered {
                        this.pointer = None;
                        if this.update_hover() {
                            cx.notify();
                        }
                    }
                }))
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
            .on_action(cx.listener(|this, _: &ZoomIn, _, cx| this.zoom_by(1.25, cx)))
            .on_action(cx.listener(|this, _: &ZoomOut, _, cx| this.zoom_by(1. / 1.25, cx)))
            .on_action(cx.listener(|this, _: &ZoomToFit, _, cx| this.fit(cx)))
            .on_action(cx.listener(|this, _: &ActualSize, _, cx| {
                let (middle, _) = this.target();
                this.glide_to(middle, 1., cx);
            }))
            .on_action(cx.listener(|this, _: &ZoomToSelection, _, cx| this.zoom_to_selection(cx)))
            .on_action(cx.listener(|this, _: &Deselect, _, cx| {
                this.select(None, cx);
                cx.notify();
            }))
            .size_full()
            .child(self.render_toolbar(cx))
            .child(body)
    }
}

/// Where a diagram's cards are kept for `config`'s database.
pub fn place(config: &tm_core::ConnectionConfig) -> String {
    UiState::place(config.id, config.current_database())
}
