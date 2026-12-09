//! Metrics boards, as TablePlus has them: objects on a canvas, each fed
//! by a query (tables, scoreboards, charts) or feeding others (input
//! fields, dropdowns, buttons), wired by links. A control's value reaches
//! the queries it is linked to as `$name`, put in as typed; submitting it
//! (or pressing a button) refreshes what it is linked to.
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
}

impl Kind {
    pub const ALL: [Kind; 8] =
        [Kind::Table, Kind::Scoreboard, Kind::Bar, Kind::Line, Kind::Pie, Kind::Input, Kind::Dropdown, Kind::Button];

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
        }
    }

    /// Runs a query of its own to show rows.
    pub fn shows_rows(self) -> bool {
        matches!(self, Kind::Table | Kind::Scoreboard | Kind::Bar | Kind::Line | Kind::Pie)
    }

    /// Holds a value others read as `$name`.
    pub fn holds_value(self) -> bool {
        matches!(self, Kind::Input | Kind::Dropdown)
    }

    /// Its size when added.
    fn size(self) -> (f32, f32) {
        match self {
            Kind::Table => (420., 260.),
            Kind::Scoreboard => (220., 140.),
            Kind::Bar | Kind::Line | Kind::Pie => (420., 280.),
            Kind::Input | Kind::Dropdown => (240., 84.),
            Kind::Button => (160., 64.),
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
            ..Default::default()
        }
    }
}

impl Board {
    pub fn new(id: u64, name: impl Into<String>) -> Self {
        Board { id, name: name.into(), ..Default::default() }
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

    /// Link `from` to `to`: not to itself, not twice, and nothing that
    /// shows rows sends (it has nothing to send).
    pub fn link(&mut self, from: u64, to: u64) -> bool {
        let sends = self.object(from).is_some_and(|o| !o.kind.shows_rows());
        let link = Link { from, to };
        if from == to || !sends || self.object(to).is_none() || self.links.contains(&link) {
            return false;
        }
        self.links.push(link);
        true
    }

    pub fn remove(&mut self, id: u64) {
        self.objects.retain(|o| o.id != id);
        self.links.retain(|l| l.from != id && l.to != id);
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
                    if !seen.insert(link.to) {
                        continue;
                    }
                    let Some(target) = self.object(link.to) else { continue };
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
