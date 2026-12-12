# TableMinus

A TablePlus-style database client, built to try out [GPUI](https://gpui.rs)
(via [gpui-kit](https://gpui-kit.com), GPUI plus a styled component library).

The goal and progress are tracked in [ROADMAP.md](ROADMAP.md).

## Run

```sh
cargo run                               # connections screen
cargo run -- samples/demo.sqlite        # open a SQLite file directly
cargo test --workspace                  # every crate's tests
scripts/bundle.sh                       # dist/TableMinus.app, icon, ad-hoc signature
```

`scripts/bundle.sh --debug` reuses the debug build, in which GPUI and the
crates it draws with are optimized all the same (`[profile.dev.package]` in
`Cargo.toml`): unoptimized, a busy window draws a few frames a second. Set
`CODESIGN_IDENTITY` to a Developer ID to sign with the hardened runtime, and
`NOTARY_PROFILE` (a `xcrun notarytool store-credentials` profile) to
notarize as well.

Edit the app icon in Icon Composer at `assets/AppIcon.icon`. After saving a
change, run `scripts/make-icon.sh` to refresh the welcome screen image and the
static ICNS. Bundling with Xcode 26 or later compiles the layered icon and its
system appearances. Older toolchains package the checked-in ICNS.

Needs Rust 1.100+ (pinned in `rust-toolchain.toml`). The first build compiles
DuckDB's C++ (a few minutes); `cargo build --no-default-features --features …`
on `tm-connect` leaves drivers out.

Driver tests also run against live servers when these are set (a
CockroachDB URL works for `TM_TEST_POSTGRES`; `TM_TEST_REDIS` takes a
comma-separated list, so Redis and Valkey run together):

```sh
export TM_TEST_POSTGRES=postgres://postgres:pw@127.0.0.1:5432/postgres
export TM_TEST_MYSQL=mysql://root:pw@127.0.0.1:3306/test
export TM_TEST_REDIS=redis://127.0.0.1:6379/0,valkey://127.0.0.1:6380/0
export TM_TEST_CLICKHOUSE=clickhouse://default:pw@127.0.0.1:8123/default
export TM_TEST_MONGO='mongodb://root:pw@127.0.0.1:27017/tm_test?authSource=admin'
export TM_TEST_CASSANDRA=cassandra://127.0.0.1:9042/tm_test
export TM_TEST_SQLSERVER='sqlserver://sa:pw@127.0.0.1:1433/master?TrustServerCertificate=true'
export TM_TEST_ORACLE=oracle://system:pw@127.0.0.1:1521/FREEPDB1   # needs Instant Client
export TM_TEST_SSH=user:password@127.0.0.1:2222                     # SSH password tunnels,
export TM_TEST_SSH_TARGET=127.0.0.1:22                              # to an address the server reaches
```

The same variables drive live tests of structure editing (`tm-schema`) and of
dump-and-restore (`tm-dump`, Postgres and MySQL).

The D1, libSQL, Elasticsearch, InfluxDB, DynamoDB, BigQuery, Snowflake and Athena drivers are tested against a local mock of
their APIs.

Debug builds take a script in `TM_DEV`, to reach a screen for a screenshot
without a mouse. A run with it does not bring the app forward.

Steps are separated by `;` and run a moment apart:

- anywhere: `wait` (draws a frame, so an opening dialog's animation runs
  before the next step), `toast:MESSAGE` (or `toast:error …`,
  `toast:success …`), `prefs` (opens Preferences), `agents` (Agent Activity),
  `sleep:MS` (waits, drawing, such as while an agent sends requests),
  `action:NAMESPACE::NAME`
  (any action, sent from the open tab, e.g. `action:table::AddFilter`),
  `type:TEXT` (types into what has focus), `key:KEYS` (`key:enter`,
  `key:cmd-enter`, `key:down down`), `click:X,Y` (clicks at a point of the
  window, in points from its top left; `dblclick:X,Y` double-clicks;
  `rclick:X,Y` right-clicks, for a context menu;
  `click-other:X,Y` clicks in the first other window, such as Preferences;
  `hover:X,Y` only moves the window's pointer there, to show a tooltip;
  `drag:X,Y,X2,Y2` presses at one point and lets go at the other, and
  `timed-drag:X,Y,X2,Y2` does so drawing a frame per move and prints the
  frames' mean and worst times (with the `shots` feature), as do
  `timed-move:X,Y,X2,Y2` for the pointer, `timed-scroll:X,Y,DY` and
  `timed-type:TEXT`, which types TEXT a key a frame;
  `scroll:X,Y,DX,DY` scrolls there, and `zoom:X,Y,DY` does so holding ⌘),
  and `shot:NAME`, which writes the
  window as `NAME.png` into `TM_SHOTS` (default: the current directory);
  `shot-other:NAME` writes the other windows as `NAME-1.png`…;
- on the connections screen: `picker` opens the engine picker, `form` the
  first connection's form, `fold:GROUP` folds a group, `connect:NAME` connects
  to a saved connection, `file:PATH` opens a database file,
  `export-connections:PATH` and
  `import-connections:PATH` skip the file prompts; `TM_DEV=settings` opens
  Preferences instead; at any time, `another` shows the connections screen to
  open another connection in the window, and `session:N` switches to the Nth
  open one (from 0);
- once a file or connection is open: `open:NAME` (a table, else a function or
  sequence), `structure` (or `structure:info`, `structure:ddl`…), `query:SQL`,
  `sql:TEXT` (a query tab holding TEXT, `\n` for newlines, not run),
  `open-sql:PATH` (a `.sql` file in a query tab), `sort:COLUMN`, `select:ROW`, `edit:ROW,COLUMN,TEXT`, `paste:TEXT` (⌘V of
  TEXT into the selected cell, `\t` and `\n` for tabs and newlines, without
  the clipboard), `panel` (the details
  panel), `console`, `find` (⌘P), `fold:schema:NAME` (folds a schema),
  `follow:ROW,COLUMN` (a foreign key's arrow), `assistant` (the assistant
  panel), `ask:TEXT` (sends TEXT to it), `ask-table[:TABLE]` (asks it about
  TABLE, or the table tab shown with its filter), `diagram` (the ER diagram;
  `diagram:TABLE` shows that table in it), `diagram-export:PATH` (saves it
  as PATH, `.png` or `.svg`), `drop:TABLE`, `truncate:TABLE`,
  `import:CSV_PATH` (the open table's import dialog), `export:csv,all,PATH`
  (Save in its export dialog; `page` for the rows shown; any format's
  extension), `backup` (the dialog), `backup-to:PATH` and `restore:PATH`
  (without the dialogs), `newtable`, and on MySQL `migrate[:TARGET]`
  (Migrate to PostgreSQL, into the saved connection TARGET),
  `migrate-check`, `migrate-run`, `migrate-view:tables|objects|issues|log|sql` and
  `migrate-expand:TABLE`.

Shots need the `shots` feature. They render the window off screen, and a run
that sets `TM_SHOTS` never shows its windows, so it can run while you work:

```sh
TM_DEV='wait;open:orders;panel;select:2;shot:orders' TM_SHOTS=/tmp \
  cargo run --features shots -- samples/demo.sqlite
```

A step that holds a `;` (several statements) writes it `\;`. The first step
is sometimes skipped, so start with `wait`.

## Release

```sh
scripts/release.sh 0.2.0                # sets the version, commits, tags v0.2.0
git push origin main v0.2.0             # builds and publishes it
```

The tag runs `.github/workflows/release.yml`. It builds the app on GitHub's
macOS runners for Apple Silicon and Intel, and publishes a disk image and a
zip of each as a GitHub release, with `SHA256SUMS.txt` and notes made from
the commits since the last tag (features, fixes, performance). The release
stays a draft until every build is up; running a failed workflow again
picks up the same draft. A tag that doesn't match `Cargo.toml`'s version
stops before anything is built.

Without these repository secrets the app is signed ad hoc, and the notes
say how to open it; with them it's signed with a Developer ID, hardened, and
notarized:

| Secret | What |
| --- | --- |
| `MACOS_CERTIFICATE` | The Developer ID Application certificate with its private key, exported from Keychain Access as `.p12`, in base64 (`base64 -i cert.p12 \| pbcopy`) |
| `MACOS_CERTIFICATE_PASSWORD` | The `.p12`'s password |
| `NOTARY_KEY` | An App Store Connect API key (`.p8`), in base64 |
| `NOTARY_KEY_ID` | That key's ID |
| `NOTARY_ISSUER_ID` | Its issuer ID |

## What works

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
  the table) with the DDL shown before it runs; triggers, table info (rows,
  size), DDL; new table. Compare Structure (File menu) sets this database's
  tables and views against another saved connection's and writes what makes
  them match, to open in a query tab or run from the dialog (in one
  transaction where the engine can undo DDL)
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
  time.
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
  file needs only the colours it wants, the rest are mixed from them); AI and
  Agents
- ⌘P open anything, ⌘K switch database, ⌘T new query, ⌘W close tab, ⌘R
  reload, ⌘0 sidebar

## Layout

A Cargo workspace, one crate per concern (see the table in ROADMAP.md):

```
crates/
  app/              the GPUI app (binary `tableminus`)
  core/             Value, QueryResult, Dialect, ConnectionConfig, Database trait, console log
  sql/              split, statement under cursor, format, read-only check
  edit/             pending changes -> UPDATE / INSERT / DELETE (or Mongo / Redis commands)
  schema/           structure changes -> ALTER / CREATE / DROP per engine
  export/           CSV, TSV, JSON, SQL, Markdown
  import/           CSV -> batched INSERTs
  dump/             backup to SQL and restore
  migrate/          MySQL / MariaDB -> PostgreSQL: plan, data checks, resumable copy
  store/            connections, history, favourites, settings, keychain
  ssh/              SSH tunnels through the system ssh
  http/             HTTPS + JSON client (and mock server) for HTTP drivers and AI
  aws/              AWS credentials and signed calls, for DynamoDB and Athena
  ai/               the assistant's providers and prompts
  diagram/          the ER diagram's model and layout
  mcp/              the local MCP server agents use the connections through
  driver-sqlite/    driver-postgres/    driver-mysql/    driver-duckdb/
  driver-clickhouse/  driver-cassandra/  driver-redis/   driver-mongo/
  driver-d1/        driver-libsql/      driver-bigquery/  driver-snowflake/
  driver-elasticsearch/ driver-influxdb/ driver-dynamodb/ driver-athena/
  driver-sqlserver/ driver-oracle/ driver-vertica/
  connect/          tunnel + pick the driver
```
