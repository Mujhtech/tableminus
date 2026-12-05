# TableMinus roadmap

## Goal

Build a native GPUI database client that matches TablePlus feature for feature:
fast, keyboard-driven, safe to point at production, and pleasant to look at.

Done means someone who uses TablePlus every day could switch to TableMinus for a
week and not miss anything in the sections below.

## Workspace

Each concern is its own crate, so it can be tested and reused without the UI.

| Crate | Owns |
| --- | --- |
| `tableminus` (`crates/app`) | The GPUI application: windows, views, actions, keymap |
| `tm-core` | Shared types: `Value`, `QueryResult`, `TableInfo`, `ColumnInfo`, `Dialect`, `ConnectionConfig`, and the `Database` trait |
| `tm-sql` | SQL text: statement splitting, statement under the cursor, formatting, keywords |
| `tm-edit` | Pending grid changes (updates, inserts, deletes) and the statements that commit them (SQL, ClickHouse mutations, Mongo and Redis commands) |
| `tm-schema` | Structure changes: ALTER / CREATE / DROP / TRUNCATE and indexes, per engine |
| `tm-export` | Export of result sets: CSV, TSV, JSON, SQL `INSERT`, Markdown |
| `tm-import` | CSV import: parsing, column matching, typed batched INSERTs |
| `tm-dump` | Backup to SQL (through any driver, or pg_dump / mysqldump / sqlite3) and restore |
| `tm-store` | Saved connections, query history, favourites, settings; passwords and AI keys in the system keychain |
| `tm-ssh` | SSH tunnels that local drivers connect through |
| `tm-http` | Blocking HTTPS + JSON client for the HTTP-based drivers and the AI providers (replies streamed by line), and a mock server for their tests |
| `tm-diagram` | The ER diagram: tables and foreign keys as cards and links, and a layered layout |
| `tm-migrate` | MySQL / MariaDB to PostgreSQL: the plan, the checks the data decides, and a resumable copy with `COPY` |
| `tm-ai` | The assistant's providers (Anthropic, OpenAI-compatible, Gemini): streamed chat, model lists, and its prompts |
| `tm-mcp` | A local MCP server (Streamable HTTP on 127.0.0.1) through which agents list connections, read structure and run SQL; reports each call to the app |
| `tm-driver-sqlite` | SQLite driver (rusqlite, bundled) |
| `tm-driver-postgres` | PostgreSQL and CockroachDB driver (TLS via `sslmode`) |
| `tm-driver-mysql` | MySQL / MariaDB driver |
| `tm-driver-duckdb` | DuckDB driver (bundled, results via Arrow) |
| `tm-driver-clickhouse` | ClickHouse driver (HTTP interface) |
| `tm-driver-cassandra` | Cassandra / ScyllaDB driver (CQL, scylla crate) |
| `tm-driver-redis` | Redis and Valkey driver: a `keys` table and Redis commands |
| `tm-driver-mongo` | MongoDB driver: collections as tables, mongosh-style calls |
| `tm-driver-d1` | Cloudflare D1 driver (Cloudflare API) |
| `tm-driver-bigquery` | Google BigQuery driver (REST API; service account or gcloud) |
| `tm-driver-snowflake` | Snowflake driver (SQL API v2; access token) |
| `tm-driver-sqlserver` | SQL Server / Azure SQL driver (TDS via tiberius) |
| `tm-driver-oracle` | Oracle driver (ODPI-C via the `oracle` crate; needs Instant Client) |
| `tm-connect` | Opening a connection: SSH tunnel, then the right driver (one cargo feature per driver) |

More engines are new `tm-driver-*` crates behind the same trait.

"Checked on screen" below means someone has looked at it in the running app.
Every screen has been, through scripted debug runs (`TM_DEV`, see the
README). What is still `[~]` is the cloud engines, tested only against mocks
of their APIs, and Oracle, which needs a server to run against.

## Milestones

Status: `[x]` done · `[~]` partial · `[ ]` not started

### M1: Foundations
- [x] GPUI window, theme, components (gpui-kit)
- [x] SQLite and PostgreSQL drivers
- [x] Connections screen: create, edit, test, delete, open a SQLite file
- [x] Sidebar of tables and views with search
- [x] Table tab: paged grid, WHERE filter, Data / Structure toggle
- [x] SQL tab: highlighted editor, run, results grid
- [x] Cargo workspace, one crate per concern

### M2: Everyday querying
- [x] MySQL / MariaDB driver
- [x] ⌘↩ runs the statement under the cursor (or the selection), ⌘⇧↩ runs everything
- [x] Several result sets from one run, one result tab each
- [x] Query history (searchable, per connection)
- [x] Saved queries (favourites)
- [x] Format SQL (⌘I)
- [x] Autocomplete: keywords, tables, columns, `alias.` columns
- [x] Cancel a running query (⌘.)
- [x] EXPLAIN view (⌘⇧E; plan as rows, per engine)

### M3: Editing data
- [x] Double-click a cell to edit; Tab / ⇧Tab / Enter / Esc
- [x] Set NULL, set DEFAULT, set empty string
- [x] Insert row (⌘I), duplicate row (⌘D), delete rows (⌘⌫)
- [x] Changes are pending until committed: highlighted cells, inserted and deleted rows
- [x] Review the generated SQL before committing (⌘⇧P)
- [x] ⌘S commits in a transaction, discard throws pending changes away (and Undo in its toast brings them back)
- [x] Details panel on the right (⌘⇧D): the selected row of a table or query
  result (editable where the grid is), or the selected column, index or
  foreign key of a table's structure
- [x] Copy rows as TSV, CSV, JSON or SQL `INSERT`
- [x] ⌘V pastes into the selected cell; tab-separated text (from a spreadsheet, or Copy Row as TSV) fills a block of cells from there
- [x] Changes in several tables at once, in one place: the toolbar counts them (per table on hover) and commits them together in one transaction (⌘S), discards them, or previews every statement grouped by table (⌘⇧P, or a click on the count), where any change can be left out
- [x] Double-click the empty space below the last row (or an empty table) to add a row, filled with DEFAULT; the same below a structure's last column adds a column. Pending rows show in yellow: a new row all over, an edited one faintly with its changed cells stronger
- [x] Filter builder (⌘F): column, operator, value; several filters combined
- [x] Server-side sort (ORDER BY) instead of sorting one page
- [x] Follow a foreign key to the referenced row (arrow in FK cells)

### M4: Connections like TablePlus
- [x] SSH tunnel (key, agent or password via system `ssh`; tested live against an OpenSSH server)
- [x] SSL / TLS options: Postgres `sslmode`, MySQL (require / verify, tested live), Mongo, Cassandra, SQL Server, Redis, ClickHouse
- [x] Passwords in the macOS keychain, not in the JSON file
- [x] Connection colour and tag (local, development, testing, staging, production)
- [x] Safe mode: confirm writes on production connections (grid commits and SQL)
- [x] Connection groups
- [x] Connect from a URL (`postgres://…`, `sqlserver://…?TrustServerCertificate=true`, …)
- [x] Import / export connections as JSON, without passwords; a connection already in the list is skipped
- [x] Each connection in its own window (⌘N)
- [x] Several connections in one window, from any engine, as tabs under the toolbar (as TablePlus's window tabs): ⌘⇧O or the toolbar opens another, a click or ⌃⌘] / ⌃⌘[ switches, closing one with uncommitted changes asks first
- [x] Switch database / schema / keyspace / dataset (⌘K): every driver lists them (checked on screen with Redis)
- [x] Open anything (⌘P): tables, views, functions, procedures, sequences

### M5: Structure
- [x] Columns, indexes, foreign keys, triggers and DDL from every driver (tested live)
- [x] Edit structure: add, rename, change, drop columns; add and drop indexes; DDL review before it runs (DDL tested live on Postgres, MySQL, SQL Server, ClickHouse); ⌘I, ⌘⌫ and ⌘S as on data
- [x] Column comments: shown and edited in the structure and New Table, on Postgres, MySQL, DuckDB, ClickHouse, SQL Server, Oracle, Snowflake and BigQuery (tested live on DuckDB)
- [x] Create, drop and truncate tables (sidebar menu, New Table dialog)
- [x] Functions, procedures and sequences in the sidebar, opening their definition (checked on screen with DuckDB macros and sequences)
- [x] Table info: rows (exact or estimate), size, comment, engine details
- [x] ER diagram (⌘⇧R): tables as cards, foreign keys as crow's-foot links, laid out by layers; drag (positions kept per database), pan, zoom, fit, re-arrange; one schema at a time, read only when shown; the selected table's columns and relationships in Details (checked on screen with SQLite and DuckDB)
- [ ] ER diagram: export as PNG or SVG

### M6: Import, export, backup
- [x] Export the loaded rows, or every row of the table, read page by page (⌘E)
- [x] Import CSV into a table: delimiter sniffing, header matching, typed values
- [x] Back up to SQL and restore from SQL (round trip tested live on Postgres and MySQL, and on screen with SQLite; pg_dump / mysqldump / sqlite3 used when installed)
- [x] Migrate a MySQL or MariaDB database to PostgreSQL, after pgstream: dry-run check, data-decided types, one-snapshot keyset copy with COPY, stop and resume from a checkpoint, SQL left for review (tested live: MySQL 8.4 and MariaDB 11.4 into PostgreSQL 17)
- [ ] Migrate: views, routines and triggers translated, not only listed

### M7: Polish
- [x] Dark mode following the system, or set in Preferences
- [x] Themes in Preferences: TableMinus, One, GitHub, Solarized, Gruvbox, Catppuccin and Tokyo Night, each light and dark, the SQL editor's colours included
- [x] Preferences window (⌘,): appearance, font size, rows per page, safe mode, history
- [x] Console of every statement and metadata request (⌘⇧L)
- [x] Menu bar with every action and its shortcut
- [x] App icon and bundle (`scripts/bundle.sh`): ad-hoc signed, or Developer ID + notarization when configured

### M8: More engines
Every engine has its own form fields (`Driver::fields`), URL scheme, quoting
and filter syntax. Self-hosted engines are tested live against Docker; the
cloud ones against a mock of their HTTP API (not yet against the real
services).

- [x] CockroachDB (Postgres driver; catalog differences handled)
- [x] DuckDB (file or in-memory)
- [x] ClickHouse (grid edits as `ALTER TABLE … UPDATE / DELETE` mutations, applied one by one)
- [x] Cassandra / ScyllaDB (edits commit as a logged BATCH)
- [x] Redis and Valkey (keys table with type, TTL, size, preview; commands per line; edit values, TTLs and names)
- [x] MongoDB (sampled columns, query-document filter, `db.coll.find(…)` calls; `authSource`, TLS; edit documents)
- [~] Cloudflare D1 (mock-tested; edits sent as one request)
- [~] BigQuery (mock-tested, incl. service-account sign-in; edits as one transaction; scripts with DECLARE run as one job; dry-run EXPLAIN)
- [~] Snowflake (mock-tested; edits as BEGIN … COMMIT)
- [x] Connection form, engine picker and per-engine filter bar, all usable from the keyboard (checked on screen; MongoDB's query-document filter only against its driver tests, as no server runs here)
- [x] Editing documents and keys in the grid (Mongo `updateOne`, Redis `SET`/`HSET`; tested live)
- [x] SQL Server / Azure SQL (tested live against SQL Server 2022)
- [~] Oracle (builds; not yet run against a server)

### M9: Assistant
Learned from pgbot: the model sees the schema, never the rows, and is
told not to guess names. Tested against mocks of each API and, on screen,
a local OpenAI-compatible mock; not yet against the real services.

- [x] Preferences → AI: provider (Anthropic, OpenAI, Gemini, OpenRouter, Ollama, LM Studio, any OpenAI-compatible server), API key in the Keychain, address, model picked from the provider's list
- [x] Assistant beside Details (⌘⇧A): a chat per connection, streamed Markdown, Stop, Retry, New chat
- [x] Queries in answers: Copy, and Insert into the open query tab; never run by themselves
- [x] Fix with AI on a failed statement; Replace puts the fix in its place
- [x] Explain with AI (⌥⌘E), with the plan after Explain
- [ ] Ask from a table tab (its columns and filter as context)
- [ ] Keep conversations between launches

### M10: Agents
Agents on the Mac (Claude Code, Cursor, VS Code…) use the connections over
MCP; TableMinus keeps the passwords and shows what they do. Tested with a
scripted client against SQLite, on screen; not yet with each agent.

- [x] MCP server on 127.0.0.1, off by default (Preferences → Agents: on, port, changes): Streamable HTTP with sessions, Host and Origin checked so web pages can't reach it
- [x] Tools: list_connections, list_tables, describe_table, run_query (rows capped, cells cut short)
- [x] Changes to data: Read only, Ask (Allow or Decline in the window, which opens itself) or Allow; Production always asks
- [x] Agent Activity (⌘⇧M): agents connected, every call live with its SQL, time and the rows returned; how to connect each agent; a toolbar light while agents are connected or at work
- [ ] Resources and prompts (tables as resources, a schema prompt)
- [ ] Remember allowed statements for the session
