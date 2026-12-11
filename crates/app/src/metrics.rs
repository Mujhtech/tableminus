//! Metrics boards, as TablePlus has them: objects on a canvas, each fed
//! by a query (tables, scoreboards, charts) or feeding others (input
//! fields, dropdowns, buttons), wired by links. A control's value reaches
//! the queries it is linked to as `$name`, put in as typed; submitting it
//! (or pressing a button) refreshes what it is linked to. Exporters save a
//! query's rows to a file, importers load a file into a table, and a
//! connection object has what it is linked to run on another connection.
//!
//! This is the model: what a board is, as saved, and how values and events
//! flow along its links. `ui::metrics` draws it.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

/// A connection's boards, as saved.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Boards {
    pub boards: Vec<Board>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Board {
    pub id: u64,
    pub name: String,
    pub objects: Vec<Object>,
    pub links: Vec<Link>,
}

/// A link: events and values go from `from` to `to`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Link {
    pub from: u64,
    pub to: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Kind {
    #[default]
    Table,
    /// One figure, large, and a line under it.
    Scoreboard,
    Bar,
    Line,
    Pie,
    /// Text typed in, as `$name`.
    Input,
    /// A value picked, as `$name`: from a list, or a query's first column.
    Dropdown,
    /// Sends an event to what it is linked to.
    Button,
    /// Saves its query's rows to a file: CSV, JSON, SQL…
    Exporter,
    /// Loads a CSV, JSON or SQL file into a table; then what it is linked
    /// to runs again.
    Importer,
    /// A saved connection (and database) for what it is linked to, in
    /// place of the board's own.
    Connection,
}

impl Kind {
    pub const ALL: [Kind; 11] = [
        Kind::Table,
        Kind::Scoreboard,
        Kind::Bar,
        Kind::Line,
        Kind::Pie,
        Kind::Input,
        Kind::Dropdown,
        Kind::Button,
        Kind::Exporter,
        Kind::Importer,
        Kind::Connection,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Kind::Table => "Data Table",
            Kind::Scoreboard => "Scoreboard",
            Kind::Bar => "Bar Chart",
            Kind::Line => "Line Chart",
            Kind::Pie => "Pie Chart",
            Kind::Input => "Input Field",
            Kind::Dropdown => "Dropdown",
            Kind::Button => "Button",
            Kind::Exporter => "Exporter",
            Kind::Importer => "Importer",
            Kind::Connection => "Connection",
        }
    }

    /// What agents call it (`list_boards`, `add_metric`).
    pub fn name(self) -> &'static str {
        match self {
            Kind::Table => "table",
            Kind::Scoreboard => "scoreboard",
            Kind::Bar => "bar",
            Kind::Line => "line",
            Kind::Pie => "pie",
            Kind::Input => "input",
            Kind::Dropdown => "dropdown",
            Kind::Button => "button",
            Kind::Exporter => "exporter",
            Kind::Importer => "importer",
            Kind::Connection => "connection",
        }
    }

    pub fn named(name: &str) -> Option<Kind> {
        Kind::ALL.into_iter().find(|kind| kind.name() == name)
    }

    /// Runs a query of its own to show rows.
    pub fn shows_rows(self) -> bool {
        matches!(self, Kind::Table | Kind::Scoreboard | Kind::Bar | Kind::Line | Kind::Pie)
    }

    /// Holds a value others read as `$name`.
    pub fn holds_value(self) -> bool {
        matches!(self, Kind::Input | Kind::Dropdown)
    }

    /// Has a green dot, to link from: values and events go along its
    /// links (a connection object's connection, an importer's "done").
    pub fn sends(self) -> bool {
        matches!(self, Kind::Input | Kind::Dropdown | Kind::Button | Kind::Importer | Kind::Connection)
    }

    /// Reaches the database, so a connection object can stand in for the
    /// board's own.
    pub fn uses_connection(self) -> bool {
        self.shows_rows() || matches!(self, Kind::Dropdown | Kind::Exporter | Kind::Importer)
    }

    /// Its size when added.
    fn size(self) -> (f32, f32) {
        match self {
            Kind::Table => (420., 260.),
            Kind::Scoreboard => (220., 140.),
            Kind::Bar | Kind::Line | Kind::Pie => (420., 280.),
            Kind::Input | Kind::Dropdown => (240., 84.),
            Kind::Button => (160., 64.),
            Kind::Exporter | Kind::Importer => (220., 84.),
            Kind::Connection => (240., 84.),
        }
    }
}

/// When an object runs its query again.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Refresh {
    /// Every so many seconds, and on events.
    Every(u32),
    /// Only when an event comes along a link.
    OnEvent,
    /// Only by its refresh button (and events).
    Manual,
}

impl Default for Refresh {
    fn default() -> Self {
        Refresh::Manual
    }
}

impl Refresh {
    /// The choices offered, as TablePlus offers them.
    pub const CHOICES: [Refresh; 10] = [
        Refresh::Manual,
        Refresh::OnEvent,
        Refresh::Every(1),
        Refresh::Every(5),
        Refresh::Every(10),
        Refresh::Every(30),
        Refresh::Every(60),
        Refresh::Every(5 * 60),
        Refresh::Every(10 * 60),
        Refresh::Every(30 * 60),
    ];

    pub fn label(self) -> String {
        match self {
            Refresh::Manual => "Do not auto refresh".into(),
            Refresh::OnEvent => "Refresh on event".into(),
            Refresh::Every(s) if s < 60 => format!("Every {s} second{}", if s == 1 { "" } else { "s" }),
            Refresh::Every(s) => format!("Every {} minute{}", s / 60, if s == 60 { "" } else { "s" }),
        }
    }
}

/// When an input or dropdown passes its value on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Submit {
    /// Return in the field; a dropdown on a new pick.
    #[default]
    OnChange,
    /// When the field loses focus (a dropdown: as OnChange).
    EndEditing,
    /// When an event comes along a link, from a button say.
    OnEvent,
}

impl Submit {
    pub fn label(self, kind: Kind) -> &'static str {
        match (self, kind) {
            (Submit::OnChange, Kind::Dropdown) => "Submit on value change",
            (Submit::OnChange, _) => "Submit on Enter",
            (Submit::EndEditing, _) => "Submit on end editing",
            (Submit::OnEvent, _) => "Submit on event",
        }
    }
}

/// Where an object sits on the canvas, in points.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Frame {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Object {
    pub id: u64,
    pub kind: Kind,
    pub label: String,
    pub frame: Frame,
    /// Its SQL: the rows it shows; a dropdown's values (its first column),
    /// when it has no list.
    pub query: String,
    pub refresh: Refresh,
    /// A chart's x axis or a pie's labels; a scoreboard's figure.
    pub x: String,
    /// A chart's y axes (a pie's value is the first); a scoreboard's line
    /// under the figure.
    pub y: Vec<String>,
    /// An input's or dropdown's name in queries, without the `$`.
    pub variable: String,
    pub submit: Submit,
    /// A dropdown's values, when it has a list.
    pub values: Vec<String>,
    /// An input's or dropdown's value, as last submitted.
    pub value: String,
    /// An exporter's file type, as its extension: `csv`, `json`, `sql`…
    pub format: String,
    /// An importer's table, and its schema where the database has them.
    pub table: String,
    pub schema: String,
    /// A connection object's saved connection, and the database it opens
    /// there (its own when empty).
    pub connection: u64,
    pub database: String,
    /// The agent that added it, by name, until the user changes it; empty
    /// when it is the user's, so agents ask before changing it.
    pub agent: String,
}

impl Object {
    pub fn new(id: u64, kind: Kind, at: (f32, f32)) -> Self {
        let (w, h) = kind.size();
        Object {
            id,
            kind,
            label: kind.label().to_string(),
            frame: Frame { x: at.0, y: at.1, w, h },
            refresh: if kind.shows_rows() { Refresh::Manual } else { Refresh::OnEvent },
            variable: if kind.holds_value() { "input".into() } else { String::new() },
            format: if kind == Kind::Exporter { "csv".into() } else { String::new() },
            ..Default::default()
        }
    }
}

/// What an agent does to an object it names by [`agent_id`].
#[derive(Clone, Debug, PartialEq)]
pub enum Edit {
    Change(Change),
    Remove,
}

/// What `update_metric` changes in an object: each field that is `Some`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Change {
    pub kind: Option<Kind>,
    /// Empty: its kind's name.
    pub label: Option<String>,
    pub query: Option<String>,
    pub x: Option<String>,
    pub y: Option<Vec<String>>,
    pub refresh: Option<Refresh>,
}

impl Change {
    pub fn apply(&self, object: &mut Object) {
        if let Some(kind) = self.kind {
            // A label that was only its kind's name follows the kind.
            if object.label == object.kind.label() && self.label.is_none() {
                object.label = kind.label().to_string();
            }
            object.kind = kind;
        }
        if let Some(label) = &self.label {
            object.label = if label.trim().is_empty() { object.kind.label().to_string() } else { label.trim().to_string() };
        }
        if let Some(query) = &self.query {
            object.query = query.clone();
        }
        if let Some(x) = &self.x {
            object.x = x.clone();
        }
        if let Some(y) = &self.y {
            object.y = y.clone();
        }
        if let Some(refresh) = self.refresh {
            object.refresh = refresh;
        }
    }
}

/// What agents know an object by: its board's id and its own, which stay
/// as they are when boards are renamed or objects move.
pub fn agent_id(board: &Board, object: &Object) -> String {
    format!("{}-{}", board.id, object.id)
}

/// The board (its index) and object an [`agent_id`] names.
pub fn find_object(boards: &[Board], id: &str) -> Option<(usize, u64)> {
    let (board, object) = id.trim().split_once('-')?;
    let (board, object): (u64, u64) = (board.parse().ok()?, object.parse().ok()?);
    let ix = boards.iter().position(|b| b.id == board)?;
    boards[ix].object(object).map(|_| (ix, object))
}

/// A board's width in a window of the default size, in points: what
/// objects an agent adds line up across when no tab shows the board.
pub const DEFAULT_WIDTH: f32 = 850.;
/// The room around objects an agent adds.
const GAP: f32 = 20.;

impl Boards {
    /// Put `object` on the board named `board` (by name, then ignoring
    /// case): the first board when `board` is empty, a new board when none
    /// has the name. It gets an id and a place there, on a board `width`
    /// points wide. Returns the board's index and the object's id.
    pub fn add(&mut self, board: &str, mut object: Object, width: f32) -> (usize, u64) {
        let board = board.trim();
        let found = match board {
            "" => (!self.boards.is_empty()).then_some(0),
            name => self
                .boards
                .iter()
                .position(|b| b.name == name)
                .or_else(|| self.boards.iter().position(|b| b.name.eq_ignore_ascii_case(name))),
        };
        let ix = found.unwrap_or_else(|| {
            let name = if board.is_empty() { format!("Board {}", self.boards.len() + 1) } else { board.to_string() };
            self.boards.push(Board::new(tm_store::new_id(), name));
            self.boards.len() - 1
        });
        let board = &mut self.boards[ix];
        object.id = board.next_id();
        let (x, y) = board.spot((object.frame.w, object.frame.h), width);
        (object.frame.x, object.frame.y) = (x, y);
        let id = object.id;
        board.objects.push(object);
        (ix, id)
    }
}

impl Board {
    pub fn new(id: u64, name: impl Into<String>) -> Self {
        Board { id, name: name.into(), ..Default::default() }
    }

    /// Where a new object of `size` goes: right of the lowest row while it
    /// fits in `width` and is clear of the rest, else under everything, at
    /// the left.
    pub fn spot(&self, (w, h): (f32, f32), width: f32) -> (f32, f32) {
        let frames: Vec<Frame> = self.objects.iter().map(|o| o.frame).collect();
        let Some(top) = frames.iter().map(|f| f.y).reduce(f32::max) else { return (GAP, GAP) };
        let right = frames.iter().filter(|f| f.y < top + h && f.y + f.h > top).map(|f| f.x + f.w).fold(0., f32::max);
        let beside = Frame { x: right + GAP, y: top, w, h };
        let overlaps = |a: &Frame| frames.iter().any(|b| a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h);
        if beside.x + w + GAP <= width && !overlaps(&beside) {
            return (beside.x, beside.y);
        }
        let bottom = frames.iter().map(|f| f.y + f.h).fold(0., f32::max);
        (GAP, bottom + GAP)
    }

    pub fn object(&self, id: u64) -> Option<&Object> {
        self.objects.iter().find(|o| o.id == id)
    }

    pub fn object_mut(&mut self, id: u64) -> Option<&mut Object> {
        self.objects.iter_mut().find(|o| o.id == id)
    }

    /// A new id: one more than the largest.
    pub fn next_id(&self) -> u64 {
        self.objects.iter().map(|o| o.id).max().unwrap_or(0) + 1
    }

    /// Link `from` to `to`: not to itself, not twice, only from what
    /// sends, and nothing into a connection object. A connection object
    /// links only to what reaches the database, and to each such object
    /// only one connection.
    pub fn link(&mut self, from: u64, to: u64) -> bool {
        let (Some(source), Some(target)) = (self.object(from), self.object(to)) else { return false };
        let link = Link { from, to };
        if from == to || !source.kind.sends() || target.kind == Kind::Connection || self.links.contains(&link) {
            return false;
        }
        if source.kind == Kind::Connection && (!target.kind.uses_connection() || self.connection_of(to).is_some()) {
            return false;
        }
        self.links.push(link);
        true
    }

    pub fn remove(&mut self, id: u64) {
        self.objects.retain(|o| o.id != id);
        self.links.retain(|l| l.from != id && l.to != id);
    }

    /// Make every object the user's, as a copy of a board they make is.
    pub fn yours(&mut self) {
        for object in &mut self.objects {
            object.agent.clear();
        }
    }

    /// Do `edit` to object `id`, links and all.
    pub fn edit(&mut self, id: u64, edit: &Edit) {
        match edit {
            Edit::Change(change) => {
                if let Some(object) = self.object_mut(id) {
                    change.apply(object);
                }
            }
            Edit::Remove => self.remove(id),
        }
    }

    /// The values `id`'s query reads: those of the inputs and dropdowns
    /// linked to it, straight or through others (a button between). The
    /// nearest wins where two share a name.
    pub fn values_for(&self, id: u64) -> HashMap<String, String> {
        let mut values = HashMap::new();
        let mut seen = HashSet::from([id]);
        let mut wave = vec![id];
        while !wave.is_empty() {
            let mut next = Vec::new();
            for to in wave {
                for link in self.links.iter().filter(|l| l.to == to) {
                    if !seen.insert(link.from) {
                        continue;
                    }
                    if let Some(source) = self.object(link.from).filter(|o| o.kind.holds_value() && !o.variable.is_empty()) {
                        values.entry(source.variable.clone()).or_insert_with(|| source.value.clone());
                    }
                    next.push(link.from);
                }
            }
            wave = next;
        }
        values
    }

    /// The connection object linked to `id`, if one is: `id` runs there.
    pub fn connection_of(&self, id: u64) -> Option<&Object> {
        self.links
            .iter()
            .filter(|l| l.to == id)
            .filter_map(|l| self.object(l.from))
            .find(|o| o.kind == Kind::Connection)
    }

    /// The objects connection object `id` stands in for.
    pub fn using(&self, id: u64) -> Vec<u64> {
        self.links.iter().filter(|l| l.from == id).map(|l| l.to).collect()
    }

    /// What `from` submitting (or being pressed) sets off: the objects that
    /// run their queries again, and the inputs and dropdowns that submit
    /// on an event along the way, in order, each once.
    pub fn fire(&self, from: u64) -> Fired {
        let mut fired = Fired::default();
        let mut seen = HashSet::from([from]);
        let mut wave = vec![from];
        while !wave.is_empty() {
            let mut next = Vec::new();
            for source in wave {
                for link in self.links.iter().filter(|l| l.from == source) {
                    let Some(target) = self.object(link.to) else { continue };
                    // A connection object's links carry a connection, not
                    // events.
                    if self.object(source).is_some_and(|o| o.kind == Kind::Connection) || !seen.insert(link.to) {
                        continue;
                    }
                    if target.kind.shows_rows() || (target.kind == Kind::Dropdown && !target.query.trim().is_empty()) {
                        fired.refresh.push(target.id);
                    }
                    let passes_on = match target.kind {
                        Kind::Input | Kind::Dropdown => target.submit == Submit::OnEvent,
                        Kind::Button => true,
                        _ => false,
                    };
                    if passes_on {
                        if target.kind.holds_value() {
                            fired.submit.push(target.id);
                        }
                        next.push(target.id);
                    }
                }
            }
            wave = next;
        }
        fired
    }
}

/// What an event sets off: see [`Board::fire`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Fired {
    pub refresh: Vec<u64>,
    pub submit: Vec<u64>,
}

/// `query` with each `$name` among `values` put in as its value, as typed:
/// a string wants its quotes in the query (`'%$name%'`). Other `$`s (`$1`,
/// `$$`, unknown names) stay as they are.
pub fn bind(query: &str, values: &HashMap<String, String>) -> String {
    let mut out = String::with_capacity(query.len());
    let mut rest = query;
    while let Some(at) = rest.find('$') {
        out.push_str(&rest[..at]);
        let after = &rest[at + 1..];
        let len = after
            .char_indices()
            .find(|(i, c)| !(c.is_alphanumeric() || *c == '_') || (*i == 0 && c.is_ascii_digit()))
            .map_or(after.len(), |(i, _)| i);
        match values.get(&after[..len]).filter(|_| len > 0) {
            Some(value) => out.push_str(value),
            None => out.push_str(&rest[at..at + 1 + len]),
        }
        rest = &after[len..];
    }
    out.push_str(rest);
    out
}

/// The `$name`s `query` reads.
pub fn names(query: &str) -> Vec<String> {
    let mut names = Vec::new();
    for (at, _) in query.match_indices('$') {
        let after = &query[at + 1..];
        let len = after.find(|c: char| !(c.is_alphanumeric() || c == '_')).unwrap_or(after.len());
        let name = &after[..len];
        if !name.is_empty() && !name.starts_with(|c: char| c.is_ascii_digit()) && !names.iter().any(|n| n == name) {
            names.push(name.to_string());
        }
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    fn values(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn values_go_in_as_typed() {
        let v = values(&[("name", "ada"), ("days", "7")]);
        assert_eq!(
            bind("SELECT * FROM users WHERE name LIKE '%$name%' AND age > $days", &v),
            "SELECT * FROM users WHERE name LIKE '%ada%' AND age > 7"
        );
        assert_eq!(bind("SELECT $1, $$x$$, $other, $", &v), "SELECT $1, $$x$$, $other, $", "the rest stay");
        assert_eq!(bind("$name$days", &v), "ada7");
        assert_eq!(names("WHERE a = $name AND b = $days OR c = $name AND d = $1"), ["name", "days"]);
    }

    /// An input and a dropdown feed a button that refreshes a table and a
    /// chart; a second input submits on its own.
    fn board() -> Board {
        let mut board = Board::new(1, "Sales");
        for (id, kind) in [(1, Kind::Input), (2, Kind::Dropdown), (3, Kind::Button), (4, Kind::Table), (5, Kind::Bar), (6, Kind::Input)] {
            board.objects.push(Object::new(id, kind, (0., 0.)));
        }
        board.object_mut(1).unwrap().submit = Submit::OnEvent;
        board.object_mut(1).unwrap().value = "ada".into();
        let dropdown = board.object_mut(2).unwrap();
        (dropdown.variable, dropdown.value, dropdown.submit) = ("region".into(), "'EU'".into(), Submit::OnEvent);
        board.object_mut(6).unwrap().value = "bola".into();
        for (from, to) in [(3, 1), (3, 2), (1, 4), (2, 4), (2, 5), (6, 5)] {
            assert!(board.link(from, to));
        }
        board
    }

    #[test]
    fn links_carry_values_and_events() {
        let board = board();
        assert_eq!(board.values_for(4), values(&[("input", "ada"), ("region", "'EU'")]));
        assert_eq!(board.values_for(5), values(&[("input", "bola"), ("region", "'EU'")]), "the nearest input");
        assert_eq!(board.fire(3), Fired { refresh: vec![4, 5], submit: vec![1, 2] }, "the button sets both off");
        assert_eq!(board.fire(6), Fired { refresh: vec![5], submit: vec![] });
    }

    /// A connection object stands in for the board's connection where it
    /// is linked; an importer, done, sets off what it is linked to.
    #[test]
    fn connection_objects_and_importers() {
        let mut board = board();
        for (id, kind) in [(7, Kind::Connection), (8, Kind::Importer), (9, Kind::Exporter), (10, Kind::Connection)] {
            board.objects.push(Object::new(id, kind, (0., 0.)));
        }
        assert!(board.link(7, 4) && board.link(7, 9) && board.link(7, 8));
        assert!(!board.link(10, 4), "one connection each");
        assert!(!board.link(7, 1), "an input doesn't reach the database");
        assert!(!board.link(3, 7), "nothing links into a connection object");
        assert!(!board.link(9, 4), "an exporter sends nothing");
        assert_eq!(board.connection_of(4).map(|o| o.id), Some(7));
        assert_eq!(board.connection_of(5), None);
        assert_eq!(board.using(7), [4, 9, 8]);
        assert_eq!(board.fire(7), Fired::default(), "a connection isn't an event");
        assert!(board.link(8, 5) && board.link(1, 9));
        assert_eq!(board.fire(8), Fired { refresh: vec![5], submit: vec![] });
        assert_eq!(board.values_for(9), values(&[("input", "ada")]), "an exporter's query reads values too");
        assert_eq!(Object::new(9, Kind::Exporter, (0., 0.)).format, "csv");
    }

    #[test]
    fn what_agents_add_finds_its_board_and_a_place() {
        let mut boards = Boards::default();
        let score = |boards: &mut Boards, board: &str| boards.add(board, Object::new(0, Kind::Scoreboard, (0., 0.)), 1000.);
        // The first board is made when there is none.
        assert_eq!(score(&mut boards, ""), (0, 1));
        assert_eq!(boards.boards[0].name, "Board 1");
        // Scoreboards line up, four to a row 1000 points wide; then a chart
        // goes under them, and the next beside it.
        for _ in 0..3 {
            score(&mut boards, "board 1");
        }
        let (ix, id) = boards.add("Board 1", Object::new(0, Kind::Bar, (0., 0.)), 1000.);
        let (_, next) = boards.add("Board 1", Object::new(0, Kind::Line, (0., 0.)), 1000.);
        // Where there is no room beside, under.
        let (_, under) = boards.add("Board 1", Object::new(0, Kind::Pie, (0., 0.)), DEFAULT_WIDTH);
        let at = |id: u64| boards.boards[ix].object(id).map(|o| (o.frame.x, o.frame.y)).unwrap();
        assert_eq!([at(1), at(2), at(4)], [(20., 20.), (260., 20.), (740., 20.)]);
        assert_eq!([at(id), at(next), at(under)], [(20., 180.), (460., 180.), (20., 480.)]);
        // A name no board has makes one.
        assert_eq!(score(&mut boards, "Sales"), (1, 1));
        assert_eq!((boards.boards[1].name.as_str(), Kind::named("bar")), ("Sales", Some(Kind::Bar)));
        assert!(Kind::ALL.iter().all(|kind| Kind::named(kind.name()) == Some(*kind)));
    }

    #[test]
    fn agents_name_objects_and_change_them() {
        let mut boards = Boards::default();
        let (ix, id) = boards.add("Sales", Object::new(0, Kind::Bar, (0., 0.)), DEFAULT_WIDTH);
        let named = agent_id(&boards.boards[ix], boards.boards[ix].object(id).unwrap());
        assert_eq!(find_object(&boards.boards, &named), Some((ix, id)));
        for wrong in ["", "7", "x-1", &format!("{}-9", boards.boards[ix].id)] {
            assert_eq!(find_object(&boards.boards, wrong), None, "{wrong}");
        }
        // Its label was its kind's name, so it follows the kind.
        let board = &mut boards.boards[ix];
        let change = Change { kind: Some(Kind::Line), refresh: Some(Refresh::Every(60)), ..Default::default() };
        board.edit(id, &Edit::Change(change));
        let object = board.object(id).unwrap();
        assert_eq!((object.kind, object.label.as_str(), object.refresh), (Kind::Line, "Line Chart", Refresh::Every(60)));
        board.edit(id, &Edit::Change(Change { label: Some("Daily".into()), kind: Some(Kind::Bar), ..Default::default() }));
        assert_eq!(board.object(id).unwrap().label, "Daily");
        assert_eq!(board.object(id).unwrap().agent, "");
        board.object_mut(id).unwrap().agent = "Claude Code".into();
        board.yours();
        assert_eq!(board.object(id).unwrap().agent, "");
        board.edit(id, &Edit::Remove);
        assert!(board.objects.is_empty());
    }

    #[test]
    fn links_that_make_no_sense_are_refused() {
        let mut board = board();
        assert!(!board.link(4, 5), "a table sends nothing");
        assert!(!board.link(1, 1));
        assert!(!board.link(1, 4), "twice");
        assert!(!board.link(1, 99));
        board.remove(2);
        assert!(board.links.iter().all(|l| l.from != 2 && l.to != 2));
        let saved = serde_json::to_string(&Boards { boards: vec![board.clone()] }).unwrap();
        assert_eq!(serde_json::from_str::<Boards>(&saved).unwrap().boards, [board]);
    }
}
