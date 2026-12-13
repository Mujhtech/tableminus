# Features

What TableMinus does today. Shortcuts are written with macOS keys: on Linux
and Windows ⌘ is Ctrl, and Preferences → Keymap shows every key as the
system names it, a few of which differ there.

- **Engines**: SQLite, PostgreSQL, MySQL/MariaDB, CockroachDB, Amazon
  Redshift, Greenplum, SingleStore, Vertica, DuckDB, ClickHouse, Cassandra/ScyllaDB,
  Redis, Valkey, MongoDB, Cloudflare D1, libSQL/Turso, Elasticsearch/OpenSearch,
  InfluxDB 3, Amazon DynamoDB, BigQuery, Snowflake, Amazon Athena, SQL Server,
  Oracle. Redis query tabs run commands (one
  per line); Elasticsearch ones run SQL, or a request as in Kibana's Dev Tools
  (`GET /orders/_search` with its JSON body below), whose hits come back as
  rows; InfluxDB ones run SQL, or InfluxQL's `SHOW MEASUREMENTS`, `SHOW TAG
  KEYS` and the like; DynamoDB ones run PartiQL; MongoDB ones run `db.users.find({ age: { $gt: 30 } })`-style calls
- **Connections**: tags with colours, groups, SSH tunnels (key, agent or
  password), TLS options, a Unix socket for PostgreSQL, MySQL and Redis,
  statements run on connecting, keep-alive pings, connect from a URL,
  import / export (without passwords), passwords in the macOS keychain, one
  connection per window (⌘N), or several in one window as tabs (⌘⇧O opens
  another, ⌃⌘] and ⌃⌘[ switch; right-click one to close it, the others or
  all)
- **Disposable databases** (New disposable database… on the connections
  screen, or an agent's create_database): PostgreSQL 17, MySQL 8.4 or Redis 8
  in Docker for an hour, eight hours, a day or a week, then removed with its
  data (looked for at launch and every five minutes). It starts empty, or
  with a saved connection's tables, keys, indexes, views and routines,
  without its rows. On this Mac it listens on 127.0.0.1 without a password;
  on another machine (a Docker context, picked under Run on) it gets a
  password and that machine's tailnet address. They're listed in the
  Disposable group, with the time left
- **Safe mode**, per connection, in TablePlus's levels: silent, alert before
  writes or before every statement, the password before writes or before
  every statement, or read only (no editing, no Drop); left empty, a
  connection tagged Production asks before writing. Query tabs, Commit,
  imports, restores and agents' changes all go through it
- **Sidebar**: a tree of schemas (each folds; the default one starts open),
  then tables, views, functions, procedures and sequences, each folding too;
  history, favourites. A click previews a table in an italic tab that the
  next click reuses; a double click keeps it. Right-click a table to open
  its structure, rename or duplicate it, move it (or a view) to another
  schema, ask the assistant about it, export it (or several tables, a file
  each, with Export Tables…), back up, import CSV, truncate or drop it; a
  schema to create, rename or drop one; a function, procedure, sequence or
  type to open it, start another from a template or drop it (File → New
  Function…, New Procedure… and New Sequence… too).
  Each database's tabs open again as they were left, unsaved queries
  included. Right-click a tab to close it, the others or all, or to rename a
  query. A tab closed with pending changes keeps them pending, and opening
  its table brings it back
- **Table tabs**: paged grid, WHERE filter, server-side sort; inline editing
  with pending changes, on every engine including Redis keys and MongoDB
  documents; ⌘V pastes a value, or a tab-separated block from a
  spreadsheet, into the selected cell; double-click below the last row to
  add one. Edit several tables, then commit them all at once from the
  toolbar (⌘S), preview the SQL (⌘⇧P, or a click on their count) and leave
  out any change first, or discard them (Undo brings them back). A cell's
  menu filters by its value
  (equal, not equal, containing it), and in a foreign key column picks a row
  of the referenced table, searchable by its name. Columns hide from their
  header's menu or the footer's list
- **Details panel** (⌘⇧D, on the right): every field of the selected row,
  editable where the grid is, JSON indented; in a table's structure, the
  selected column, index or foreign key; in a SQL tab, the selected result
  row
- **Structure**: edit columns (add, rename, change, drop; comments too, where
  the engine keeps them), indexes and foreign keys (SQLite's by rebuilding
  the table) with the DDL shown before it runs. Indexes show and take what
  the engine lets them say: the method (btree, gin, brin…; MySQL's BTREE,
  HASH, FULLTEXT, SPATIAL), each key's column or expression, order, NULLs'
  place, collation and operator class (MySQL: prefix length), and
  PostgreSQL's INCLUDE columns, condition (partial index; SQLite's too),
  storage parameters, NULLS NOT DISTINCT and comment (MySQL's too).
  Double-click one, or Edit, to change it: a rename, new storage parameters
  or a new comment change it in place, anything else drops and makes it
  again (MySQL in one ALTER TABLE); a UNIQUE constraint's index drops with
  its constraint. Foreign keys pair one or more columns with the columns
  they reference, with their actions on delete and update, and on
  PostgreSQL MATCH FULL, DEFERRABLE / INITIALLY DEFERRED, NOT VALID (the
  rows already there left unchecked) and a comment; double-click one, or
  Edit, to change it: PostgreSQL renames, defers, validates and comments
  in place, other changes drop and add it in one ALTER TABLE (MySQL in two
  when the name stays; SQLite by rebuilding); triggers, table info (rows,
  size) with the table's options, DDL; new table. A table's options are
  set when it's made (New Table's Table options) and changed with Edit
  Options on the Info tab: its comment; on PostgreSQL UNLOGGED, the
  tablespace and storage parameters (fillfactor, autovacuum…); on MySQL the
  engine, character set, collation, row format and next AUTO_INCREMENT,
  picked from what the server offers; on SQLite STRICT and WITHOUT ROWID
  (by rebuilding the table). Compare Structure (File menu) sets this database's
  tables and views (the target) against another saved connection's (the
  source) and writes what makes them match, to open in a query tab or run
  from the dialog (in one transaction where the engine can undo DDL). It
  counts what is to be made, changed and dropped, marks each column, index,
  key and check added (+), dropped (−) or changed (~), and shows a
  difference's statements when you click it; tick all or none at once, and
  drops wait to be ticked
- **SQL tabs**: highlighted editor, run statement under cursor (⌘↩) or all
  (⌘⇧↩), one result tab per statement, EXPLAIN (⌘⇧E), format (⌘I), comment
  lines out or back in (⌘/), cancel (⌘.), save to favourites (⌘⇧S); open and
  save `.sql` files (⌘O, ⌘S, ⌥⇧⌘S). The sidebar reads the database again
  after a statement that creates, alters, renames or drops something. A
  result straight from one table with a primary key edits as a table does;
  its pending edits keep their result tab while other queries run in the
  same tab, to check them, until they're committed or discarded
- **Server**: ⌘K creates databases and schemas from the name typed, and drops
  them; File → Process List shows the server's sessions (PostgreSQL, MySQL
  and MariaDB, SQL Server, ClickHouse), refreshed every two seconds, to
  cancel a query or kill a session; File → Users and Privileges creates,
  renames and drops users, sets passwords and grants privileges (PostgreSQL,
  MySQL and MariaDB)
- **Import / export / backup**: CSV import with column matching; export of
  the page or the whole table as CSV, TSV, JSON, SQL `INSERT` or Markdown;
  back up to SQL (through the driver, or pg_dump / mysqldump / sqlite3) and
  restore from an SQL file
- **Migrate to PostgreSQL** (File menu, on a MySQL or MariaDB connection):
  copies the database into a schema of a saved PostgreSQL connection, after
  [pgstream](https://github.com/Mujhtech/pgstream). Check is the dry run:
  what each table and column becomes, and what stops the move or changes on
  the way (zero dates, NUL bytes, `TIME` past a day, `tinyint(1)` that isn't
  0 or 1). `char(36)` keys become `uuid` and `bigint unsigned` becomes
  `bigint` where the data allows. Migrate makes the tables, copies the rows
  from one snapshot in key order with `COPY`, then adds indexes, foreign
  keys, comments and identities. MySQL compresses what it sends, much
  faster over a slow link (a checkbox turns that off), and several tables
  copy at once (four by default) from MySQL snapshots of one moment: the
  binary log stood still while they opened, or a global read lock held
  writes back for that instant; failing both, one at a time. Each table's
  log line says how its time split between reading MySQL, converting rows
  and waiting for PostgreSQL. Stop keeps a checkpoint; Resume goes on from
  it, after a restart too. What needs a person (`ON UPDATE` triggers,
  full-text indexes, keys that failed) is written out as SQL to review.
  A generated column copies MySQL's values, then its SQL there makes it
  computed again from the expression translated, its indexes with it; an
  expression default is translated the same way. Views, functions,
  procedures and triggers are translated to PostgreSQL (PL/pgSQL bodies, a
  trigger function per trigger) and made after the data; one that can't be
  is listed with the reason and its MySQL source.
- **ER diagram** (⌘⇧R, or Show in Diagram on a table): every table as a
  card of its columns, keys marked, joined by its foreign keys in crow's-foot
  notation (a ring where the key may be NULL). It lays itself out with
  referenced tables to the left, a column too tall for the screen wrapping
  into several and each table level with the tables it links to; zoomed
  out too far to read, rows show as bars. Drag cards (where they go is
  kept), drag or scroll to pan, pinch or ⌘-scroll to zoom, Fit and Arrange;
  ⌘= and ⌘- zoom, ⇧1 fits, ⇧2 zooms to the selected table and ⇧0 goes to
  100%, each easing there. When some of it is out of view, a minimap in the
  corner moves the view where you click or drag. Hover or select a table to
  bring out its links, with its columns and relationships in Details; hover
  a link to see the columns it joins; double-click a table to open it. It
  shows one schema at a time (the open table's, else the default) and reads
  only that schema's tables; a menu switches where there are several, and
  keys to other schemas are counted, not drawn. Export saves it as PNG or
  SVG.
- **Metrics boards** (⌥⌘M, or View → Metrics Board): boards for each
  connection of tables, scoreboards, and bar, line and pie charts; inputs,
  dropdowns and buttons whose values go into queries as `$name`; exporters,
  importers and connection objects. Link objects so one sets off the next;
  each refreshes by hand, on events, or every so many seconds. Boards
  import and export as files
- **Assistant** (⌘⇧A, beside Details): a chat about the connection's schema
  (it sees table and column names and types, never rows); **Fix with AI** on
  a failed statement, with Replace to put the fix in its place; **Explain with
  AI** (⌥⌘E), with the plan after Explain; **Ask AI about a table** (the
  speech bubble in a table tab's footer, or the sidebar's menu), with its columns,
  indexes, foreign keys and filter. Queries in answers run only when you run
  them. Each connection's chats are kept (the latest twenty); the last one
  comes back, and Recent Chats reopens the others. Set a provider in
  Preferences → AI: Anthropic (Claude Opus
  5.5 by default), OpenAI, Gemini, OpenRouter, or Ollama, LM Studio and any
  OpenAI-compatible server; keys go to the Keychain
- **Agents over MCP** (Preferences → Agents, off until you turn it on): a
  local MCP server on 127.0.0.1 (port 7420) through which agents such as
  Claude Code, Cursor and VS Code list the connections, read tables and their
  structure and run SQL, without seeing a password. They see the saved
  connections and the files open in windows, and share a window's connection
  while it is open. **Agent Activity** (⌘⇧M, or the robot in the toolbar,
  whose dot shows agents connected, at work or waiting for you) shows which
  agents are connected and every call as it happens, with its SQL, timing
  and the rows the agent got back, and how to connect each agent. A
  statement that changes data waits for you to Allow or Decline it there
  (the window opens itself to ask), or Allow for Session, for the agent's
  changes on that connection until it disconnects; Read only refuses them,
  and Allow runs them, except on connections tagged Production, which always
  ask, and where safe mode says otherwise. They can put a query on a
  connection's metrics boards too (add_metric), as a table, a scoreboard or
  a bar, line or pie chart: the query is tried first, it asks as a change
  does (except that Allow adds it on Production too, since it only reads),
  and an open board shows it at once; list_boards reads what is there, and
  update_metric and remove_metric change or remove a metric by its id. A
  metric you made or changed yourself changes only when you allow it, each
  time. An agent that finds a bug in TableMinus, or misses a feature, can
  draft an issue for its developers (send_feedback): you read it in Agent
  Activity, and Open on GitHub opens it in your browser, filled in, with
  TableMinus's version, the system's and the engine it is about (nothing
  else of the connection). Nothing is sent until you submit it there.
  Agents can also read the connections, a connection's schema and a table's
  structure as `tableminus://` resources, and pick prompts that set them to
  work (explore_database, answer_question, optimize_query,
  build_dashboard). **Require a token**
  turns away every request without `Authorization: Bearer TOKEN`, on
  127.0.0.1 and the tailnet alike; Add (or Update) writes it into each
  agent's settings, and New Token makes another
- **Console** of everything sent to the server (⌘⇧L), passwords starred out;
  **Preferences** (⌘,):
  General (startup, rows per page, safe mode, history); Appearance (light,
  dark or the system's, with a theme for each, picked from previews:
  TableMinus, Arcade, One, GitHub, Solarized, Gruvbox, Catppuccin, Tokyo
  Night, Nord and Rosé Pine; a font and size for the interface, the data grid
  (and its row height) and the SQL editor (and its line height); every colour
  of the interface, grid and editor, with a live preview, kept with its theme
  and mode; themes of your own as JSON files in the themes folder, from Add
  Theme…, Save as Theme… or Duplicate…, to rename, export or delete; a theme
  file needs only the colours it wants, the rest are mixed from them); AI,
  Agents, and About (also About TableMinus in the app menu, Help off macOS:
  the version and system, to copy; release notes, website and source; Report
  a Bug and Request a Feature open a GitHub issue with them noted)
- **Updates**: TableMinus asks GitHub for the newest release at launch and
  once a day (Preferences → About → Check automatically, or Check Now), and
  says when one is out. On macOS, Download fetches this Mac's zip, checks it
  against the release's SHA256SUMS, and keeps it only if TableMinus's
  developer signed it and Gatekeeper accepts it; Install and Relaunch puts it
  in the running app's place and reopens (quitting asks first about pending
  changes). Elsewhere, and where the app can't replace itself (a read-only
  folder, or opened straight from Downloads), Download opens the release page
- ⌘P open anything, ⌘K switch database, ⌘T new query, ⌘W close tab, ⌘R
  reload, ⌘0 sidebar
