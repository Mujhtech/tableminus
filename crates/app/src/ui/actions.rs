//! Every action the app handles, and the default keymap.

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
        NewTable,
        /// Dump the database to an SQL file.
        BackupDatabase,
        /// Run an SQL file against the connection.
        RestoreDatabase,
        /// Copy a MySQL database into a PostgreSQL schema.
        MigrateToPostgres,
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

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("cmd-t", NewQuery, Some("Workspace")),
        KeyBinding::new("cmd-w", CloseTab, Some("Workspace")),
        KeyBinding::new("cmd-r", Reload, Some("Workspace")),
        KeyBinding::new("ctrl-tab", NextTab, Some("Workspace")),
        KeyBinding::new("ctrl-shift-tab", PrevTab, Some("Workspace")),
        KeyBinding::new("cmd-}", NextTab, Some("Workspace")),
        KeyBinding::new("cmd-{", PrevTab, Some("Workspace")),
        KeyBinding::new("cmd-p", QuickOpen, Some("Workspace")),
        KeyBinding::new("cmd-0", ToggleSidebar, Some("Workspace")),
        KeyBinding::new("cmd-k", SwitchDatabase, Some("Workspace")),
        KeyBinding::new("cmd-shift-l", ToggleConsole, Some("Workspace")),
        KeyBinding::new("cmd-shift-n", NewTable, Some("Workspace")),
        KeyBinding::new("cmd-o", OpenSqlFile, Some("Workspace")),
        KeyBinding::new("cmd-n", NewWindow, None),
        KeyBinding::new("cmd-shift-o", OpenConnection, None),
        KeyBinding::new("cmd-shift-m", ShowAgents, None),
        KeyBinding::new("cmd-ctrl-]", NextConnection, None),
        KeyBinding::new("cmd-ctrl-[", PrevConnection, None),
        KeyBinding::new("cmd-,", OpenSettings, None),
        // Deeper than the Root's tab-focus binding, so these win while a
        // cell is being edited.
        KeyBinding::new("tab", NextCell, Some("CellEditor")),
        KeyBinding::new("shift-tab", PrevCell, Some("CellEditor")),
        KeyBinding::new("escape", CancelCellEdit, Some("CellEditor")),
        KeyBinding::new("cmd-f", AddFilter, Some("TableTab")),
        // The grids copy a cell (or a selected row), and a table's grid
        // pastes into one; inputs inside the tabs bind ⌘C and ⌘V
        // themselves, deeper, and keep copying and pasting text.
        KeyBinding::new("cmd-c", gpui_kit::component::input::Copy, Some("TableTab")),
        KeyBinding::new("cmd-v", gpui_kit::component::input::Paste, Some("TableTab")),
        KeyBinding::new("cmd-c", gpui_kit::component::input::Copy, Some("QueryTab")),
        // Every open table's changes, from wherever focus is; a table's
        // structure takes ⌘S for its own.
        KeyBinding::new("cmd-s", Commit, Some("Workspace")),
        KeyBinding::new("cmd-shift-p", PreviewChanges, Some("Workspace")),
        KeyBinding::new("cmd-i", InsertRow, Some("TableTab")),
        KeyBinding::new("cmd-d", DuplicateRow, Some("TableTab")),
        KeyBinding::new("cmd-backspace", DeleteRows, Some("TableTab")),
        KeyBinding::new("cmd-shift-c", CopyRowsTsv, Some("TableTab")),
        KeyBinding::new("cmd-shift-c", CopyRowsTsv, Some("QueryTab")),
        KeyBinding::new("cmd-e", ExportData, Some("TableTab")),
        KeyBinding::new("cmd-e", ExportData, Some("QueryTab")),
        KeyBinding::new("cmd-shift-d", ToggleInspector, Some("Workspace")),
        KeyBinding::new("cmd-shift-a", ToggleAssistant, Some("Workspace")),
        KeyBinding::new("cmd-shift-r", ShowDiagram, Some("Workspace")),
        // As in drawing apps: ⇧1 fits, ⇧2 zooms to the selection, ⇧0 is
        // 100% (⌘0 is the sidebar's).
        KeyBinding::new("cmd-=", ZoomIn, Some("Diagram")),
        KeyBinding::new("cmd--", ZoomOut, Some("Diagram")),
        KeyBinding::new("shift-1", ZoomToFit, Some("Diagram")),
        KeyBinding::new("shift-2", ZoomToSelection, Some("Diagram")),
        KeyBinding::new("shift-0", ActualSize, Some("Diagram")),
        KeyBinding::new("escape", Deselect, Some("Diagram")),
        // The editor runs it itself (as its own ⌘↩); this one serves the
        // rest of the tab, and names the key in tooltips.
        KeyBinding::new("cmd-enter", RunCurrent, Some("QueryTab")),
        KeyBinding::new("cmd-shift-enter", RunAll, Some("QueryTab")),
        KeyBinding::new("cmd-i", FormatSql, Some("QueryTab")),
        KeyBinding::new("cmd-shift-s", SaveFavorite, Some("QueryTab")),
        // Deeper than the Workspace's ⌘S (commit every table's changes): a
        // query tab saves its file, as an editor does.
        KeyBinding::new("cmd-s", SaveQuery, Some("QueryTab")),
        KeyBinding::new("cmd-alt-shift-s", SaveQueryAs, Some("QueryTab")),
        KeyBinding::new("cmd-/", ToggleComment, Some("QueryTab")),
        KeyBinding::new("cmd-.", CancelQuery, Some("QueryTab")),
        KeyBinding::new("cmd-shift-e", Explain, Some("QueryTab")),
        KeyBinding::new("cmd-alt-e", ExplainWithAi, Some("QueryTab")),
    ]);
}
