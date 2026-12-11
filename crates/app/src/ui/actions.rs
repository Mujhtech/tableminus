//! Every action the app handles, and the default keymap.

use std::rc::Rc;

use gpui_kit::*;

actions!(
    workspace,
    [
        /// Open a new SQL editor tab.
        NewQuery,
        CloseTab,
        /// Reload the table list and the active tab.
        Reload,
        NextTab,
        PrevTab,
        /// Jump to a table by name.
        QuickOpen,
        ToggleSidebar,
        /// Switch to another database (or schema, keyspace, dataset).
        SwitchDatabase,
        /// Show the log of everything sent to the server.
        ToggleConsole,
        /// The right panel: details of what is selected.
        ToggleInspector,
        /// The right panel's assistant, to ask about the database.
        ToggleAssistant,
        /// The tables as cards, linked by their foreign keys.
        ShowDiagram,
        /// Charts, scoreboards and tables fed by queries, on a canvas.
        ShowMetrics,
        NewTable,
        /// A function, procedure or sequence to write in a query tab.
        NewFunction,
        NewProcedure,
        NewSequence,
        /// Dump the database to an SQL file.
        BackupDatabase,
        /// Run an SQL file against the connection.
        RestoreDatabase,
        /// Copy a MySQL database into a PostgreSQL schema.
        MigrateToPostgres,
        /// This database's tables and views against another's, and the
        /// statements that make this one match.
        CompareStructure,
        /// The server's sessions, to cancel a query or kill a process.
        ShowProcesses,
        /// The server's users and their privileges.
        ShowUsers,
        /// Several tables to files, a file each.
        ExportTables,
        /// Open `.sql` files in query tabs.
        OpenSqlFile,
    ]
);

actions!(
    app,
    [
        /// Open another window, with its own connection.
        NewWindow,
        /// Open another connection in this window, beside the others.
        OpenConnection,
        /// The window's next open connection.
        NextConnection,
        PrevConnection,
        /// Preferences.
        OpenSettings,
        /// What agents connected over MCP are doing.
        ShowAgents,
    ]
);

actions!(
    diagram,
    [
        /// Zoom the ER diagram in.
        ZoomIn,
        ZoomOut,
        /// Show every table.
        ZoomToFit,
        /// Zoom to 100%.
        ActualSize,
        /// Zoom to the selected table.
        ZoomToSelection,
        /// Clear the selection.
        Deselect,
    ]
);

actions!(
    table,
    [
        /// Commit pending changes.
        Commit,
        Discard,
        /// Show the SQL that commit would run.
        PreviewChanges,
        InsertRow,
        DuplicateRow,
        DeleteRows,
        SetNull,
        SetEmpty,
        SetDefault,
        CopyRowsTsv,
        CopyRowsJson,
        CopyRowsSql,
        ExportData,
        /// Add a column filter row.
        AddFilter,
        /// Quick filters from a cell's menu: rows with its value, without
        /// it, or containing it.
        FilterByValue,
        FilterExcludingValue,
        FilterContainingValue,
        /// A binary cell's bytes saved to a file, or a file's loaded into it.
        SaveCellToFile,
        LoadCellFromFile,
    ]
);

actions!(
    grid,
    [
        /// Keep the edit and edit the next cell.
        NextCell,
        /// Keep the edit and edit the previous cell.
        PrevCell,
        /// Drop the edit in progress.
        CancelCellEdit,
    ]
);

actions!(
    query,
    [
        /// Run the statement under the cursor.
        RunCurrent,
        /// Run every statement in the editor.
        RunAll,
        FormatSql,
        SaveFavorite,
        /// Write the query to its `.sql` file (asking where the first time).
        SaveQuery,
        /// Write the query to another `.sql` file.
        SaveQueryAs,
        /// Comment the selected lines out, or back in.
        ToggleComment,
        CancelQuery,
        /// Show how the server would run the statement under the cursor.
        Explain,
        /// Ask the assistant what the statement under the cursor does,
        /// with its plan when shown.
        ExplainWithAi,
    ]
);

/// Where a shortcut is listed in Preferences → Keymap.
pub const NAVIGATE: &str = "Navigate";
pub const TABLE_GRID: &str = "Table grid";
pub const SQL_EDITOR: &str = "SQL editor";

/// A shortcut Preferences → Keymap can change.
pub struct Shortcut {
    pub group: &'static str,
    pub label: &'static str,
    /// Its keys unless changed; the first is the one shown.
    pub keys: &'static [&'static str],
    /// Where it is bound: each of its keys is bound in each.
    contexts: &'static [Option<&'static str>],
    action: fn() -> Box<dyn Action>,
}

impl Shortcut {
    /// Its action's name, which Preferences keep changed keys under.
    pub fn id(&self) -> &'static str {
        (self.action)().name()
    }

    /// Its keys as `keymap` (Preferences') has them: as changed, none when
    /// cleared, else its own.
    pub fn keys_in(&self, keymap: &std::collections::BTreeMap<String, String>) -> Vec<String> {
        match keymap.get(self.id()) {
            Some(keys) if keys.is_empty() => vec![],
            Some(keys) => vec![keys.clone()],
            None => self.keys.iter().map(|keys| keys.to_string()).collect(),
        }
    }

    /// Whether `other` is bound where this one is too. One bound in no
    /// context works everywhere (and outranks the rest).
    pub fn shares_context(&self, other: &Shortcut) -> bool {
        self.contexts.contains(&None)
            || other.contexts.contains(&None)
            || self.contexts.iter().any(|context| other.contexts.contains(context))
    }
}

macro_rules! shortcut {
    ($group:expr, $label:expr, $action:expr, [$($keys:expr),+], [$($context:expr),+]) => {
        Shortcut {
            group: $group,
            label: $label,
            keys: &[$($keys),+],
            contexts: &[$($context),+],
            action: || Box::new($action),
        }
    };
}

const WORKSPACE: Option<&str> = Some("Workspace");
const TABLE_TAB: Option<&str> = Some("TableTab");
const QUERY_TAB: Option<&str> = Some("QueryTab");

/// The shortcuts that can be changed, in Preferences' order.
pub static SHORTCUTS: &[Shortcut] = &[
    shortcut!(NAVIGATE, "New query", NewQuery, ["cmd-t"], [WORKSPACE]),
    shortcut!(NAVIGATE, "Close tab", CloseTab, ["cmd-w"], [WORKSPACE]),
    shortcut!(NAVIGATE, "Next tab", NextTab, ["ctrl-tab", "cmd-}"], [WORKSPACE]),
    shortcut!(NAVIGATE, "Previous tab", PrevTab, ["ctrl-shift-tab", "cmd-{"], [WORKSPACE]),
    shortcut!(NAVIGATE, "Open a table", QuickOpen, ["cmd-p"], [WORKSPACE]),
    shortcut!(NAVIGATE, "Reload", Reload, ["cmd-r"], [WORKSPACE]),
    shortcut!(NAVIGATE, "Switch database", SwitchDatabase, ["cmd-k"], [WORKSPACE]),
    shortcut!(NAVIGATE, "Sidebar", ToggleSidebar, ["cmd-0"], [WORKSPACE]),
    shortcut!(NAVIGATE, "Console", ToggleConsole, ["cmd-shift-l"], [WORKSPACE]),
    shortcut!(NAVIGATE, "Details panel", ToggleInspector, ["cmd-shift-d"], [WORKSPACE]),
    shortcut!(NAVIGATE, "Assistant", ToggleAssistant, ["cmd-shift-a"], [WORKSPACE]),
    shortcut!(NAVIGATE, "ER diagram", ShowDiagram, ["cmd-shift-r"], [WORKSPACE]),
    shortcut!(NAVIGATE, "Metrics board", ShowMetrics, ["cmd-alt-m"], [WORKSPACE]),
    shortcut!(NAVIGATE, "New table", NewTable, ["cmd-shift-n"], [WORKSPACE]),
    shortcut!(NAVIGATE, "Open SQL file", OpenSqlFile, ["cmd-o"], [WORKSPACE]),
    shortcut!(NAVIGATE, "New window", NewWindow, ["cmd-n"], [None]),
    shortcut!(NAVIGATE, "Open another connection", OpenConnection, ["cmd-shift-o"], [None]),
    shortcut!(NAVIGATE, "Next connection", NextConnection, ["cmd-ctrl-]"], [None]),
    shortcut!(NAVIGATE, "Previous connection", PrevConnection, ["cmd-ctrl-["], [None]),
    shortcut!(NAVIGATE, "Agent activity", ShowAgents, ["cmd-shift-m"], [None]),
    shortcut!(NAVIGATE, "Preferences", OpenSettings, ["cmd-,"], [None]),
    // Every pending change, from wherever focus is. A query tab takes ⌘S
    // to save its query, unless its result has edits: then it commits.
    shortcut!(TABLE_GRID, "Commit changes", Commit, ["cmd-s"], [WORKSPACE]),
    shortcut!(TABLE_GRID, "Preview changes", PreviewChanges, ["cmd-shift-p"], [WORKSPACE]),
    shortcut!(TABLE_GRID, "Insert row", InsertRow, ["cmd-i"], [TABLE_TAB]),
    shortcut!(TABLE_GRID, "Duplicate row", DuplicateRow, ["cmd-d"], [TABLE_TAB]),
    shortcut!(TABLE_GRID, "Delete rows", DeleteRows, ["cmd-backspace"], [TABLE_TAB]),
    shortcut!(TABLE_GRID, "Add a filter", AddFilter, ["cmd-f"], [TABLE_TAB]),
    shortcut!(TABLE_GRID, "Copy rows as TSV", CopyRowsTsv, ["cmd-shift-c"], [TABLE_TAB, QUERY_TAB]),
    shortcut!(TABLE_GRID, "Export", ExportData, ["cmd-e"], [TABLE_TAB, QUERY_TAB]),
    // The editor runs it itself (as its own ⌘↩); this one serves the
    // rest of the tab, and names the key in tooltips.
    shortcut!(SQL_EDITOR, "Run current", RunCurrent, ["cmd-enter"], [QUERY_TAB]),
    shortcut!(SQL_EDITOR, "Run all", RunAll, ["cmd-shift-enter"], [QUERY_TAB]),
    shortcut!(SQL_EDITOR, "Cancel the query", CancelQuery, ["cmd-."], [QUERY_TAB]),
    shortcut!(SQL_EDITOR, "Explain", Explain, ["cmd-shift-e"], [QUERY_TAB]),
    shortcut!(SQL_EDITOR, "Explain with AI", ExplainWithAi, ["cmd-alt-e"], [QUERY_TAB]),
    shortcut!(SQL_EDITOR, "Format SQL", FormatSql, ["cmd-i"], [QUERY_TAB]),
    shortcut!(SQL_EDITOR, "Comment lines", ToggleComment, ["cmd-/"], [QUERY_TAB]),
    // Deeper than the Workspace's ⌘S (commit every table's changes): a
    // query tab saves its file, as an editor does.
    shortcut!(SQL_EDITOR, "Save query", SaveQuery, ["cmd-s"], [QUERY_TAB]),
    shortcut!(SQL_EDITOR, "Save query as", SaveQueryAs, ["cmd-alt-shift-s"], [QUERY_TAB]),
    shortcut!(SQL_EDITOR, "Save as favorite", SaveFavorite, ["cmd-shift-s"], [QUERY_TAB]),
];

/// Bind `keys` to `action` in `context`, unless they don't parse.
fn binding(keys: &str, action: Box<dyn Action>, context: Option<&str>, cx: &App) -> Option<KeyBinding> {
    let context = context.map(|context| KeyBindingContextPredicate::parse(context).ok().map(Rc::new));
    KeyBinding::load(keys, action, context.flatten(), false, None, cx).ok()
}

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        // Deeper than the Root's tab-focus binding, so these win while a
        // cell is being edited.
        KeyBinding::new("tab", NextCell, Some("CellEditor")),
        KeyBinding::new("shift-tab", PrevCell, Some("CellEditor")),
        KeyBinding::new("escape", CancelCellEdit, Some("CellEditor")),
        // The grids copy a cell (or a selected row), and a table's grid
        // pastes into one; inputs inside the tabs bind ⌘C and ⌘V
        // themselves, deeper, and keep copying and pasting text.
        KeyBinding::new("cmd-c", gpui_kit::component::input::Copy, Some("TableTab")),
        KeyBinding::new("cmd-v", gpui_kit::component::input::Paste, Some("TableTab")),
        KeyBinding::new("cmd-c", gpui_kit::component::input::Copy, Some("QueryTab")),
        // Suggestions where nothing's been typed yet, as in VS Code.
        KeyBinding::new("ctrl-space", gpui_kit::component::input::ShowCompletions, Some("Input && mode == editor")),
        // As in drawing apps: ⇧1 fits, ⇧2 zooms to the selection, ⇧0 is
        // 100% (⌘0 is the sidebar's).
        KeyBinding::new("cmd-=", ZoomIn, Some("Diagram")),
        KeyBinding::new("cmd--", ZoomOut, Some("Diagram")),
        KeyBinding::new("shift-1", ZoomToFit, Some("Diagram")),
        KeyBinding::new("shift-2", ZoomToSelection, Some("Diagram")),
        KeyBinding::new("shift-0", ActualSize, Some("Diagram")),
        KeyBinding::new("escape", Deselect, Some("Diagram")),
    ]);
    let mut bindings = Vec::new();
    for shortcut in SHORTCUTS {
        for keys in shortcut.keys {
            for context in shortcut.contexts {
                bindings.extend(binding(keys, (shortcut.action)(), *context, cx));
            }
        }
    }
    cx.bind_keys(bindings);
}

thread_local! {
    /// Each changed shortcut's keys as bound now, by id.
    static BOUND: std::cell::RefCell<std::collections::HashMap<&'static str, Vec<String>>> = Default::default();
}

/// Bind the keys Preferences → Keymap give, in place of the ones bound
/// before (GPUI can't take a binding back, so an `Unbind` after it outranks
/// it). Whether anything changed, for the menus to show it.
pub fn apply_keymap(cx: &mut App) -> bool {
    let keymap = crate::state::AppState::settings(cx).keymap;
    let mut bindings = Vec::new();
    BOUND.with_borrow_mut(|bound| {
        for shortcut in SHORTCUTS {
            let id = shortcut.id();
            let wanted = shortcut.keys_in(&keymap);
            let had = bound.get(id).cloned().unwrap_or_else(|| shortcut.keys.iter().map(|k| k.to_string()).collect());
            if wanted == had {
                continue;
            }
            for context in shortcut.contexts {
                for keys in &had {
                    bindings.extend(binding(keys, Box::new(Unbind(id.into())), *context, cx));
                }
                for keys in &wanted {
                    bindings.extend(binding(keys, (shortcut.action)(), *context, cx));
                }
            }
            bound.insert(id, wanted);
        }
    });
    let changed = !bindings.is_empty();
    if changed {
        cx.bind_keys(bindings);
    }
    changed
}
