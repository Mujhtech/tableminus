<p align="center">
  <img src="assets/icon-1024.png" width="112" alt="">
</p>

<h1 align="center">TableMinus</h1>

<p align="center">
  A native, keyboard-driven database client written in Rust with <a href="https://gpui.rs">GPUI</a>.
</p>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/shoreline-dark.webp">
  <img src="docs/screenshots/shoreline-light.webp" alt="TableMinus running a SQLite query that ranks bird sightings by species and observation station, above a pixel-art lake">
</picture>

<table>
  <tr>
    <td><img src="docs/screenshots/table.png" alt="A customers table with the selected row in the details panel"></td>
    <td><img src="docs/screenshots/diagram.png" alt="The ER diagram of an eleven-table schema"></td>
  </tr>
</table>

## Highlights

- **Many engines, one app**: SQLite, PostgreSQL, MySQL and MariaDB, SQL Server,
  Oracle, DuckDB, ClickHouse, CockroachDB, Redshift, Snowflake, BigQuery,
  Athena, MongoDB, Redis and Valkey, Cassandra, Elasticsearch, DynamoDB,
  Cloudflare D1, libSQL/Turso and more.
- **Edit like a spreadsheet**: changes stay pending, across tables, until you
  commit them together, with the SQL shown first.
- **SQL editor**: run the statement under the cursor or all of them, a result
  tab per statement, format, EXPLAIN, `.sql` files.
- **Structure**: columns, indexes and foreign keys, and a structure compare
  between two databases.
- **ER diagram** in crow's-foot notation, exported as PNG or SVG.
- **MySQL to PostgreSQL migration**: a dry run first, then a resumable copy,
  with views, functions and triggers translated.
- **AI assistant** that sees your schema, never your rows (Anthropic, OpenAI,
  Gemini, Ollama and others).
- **Agents over MCP**: Claude Code, Cursor and VS Code use your connections
  without seeing a password, and changes wait for your approval. They can
  draft a bug report for you to submit, too.
- **Disposable databases**: PostgreSQL, MySQL or Redis in Docker for an hour
  to a week, empty or with a saved connection's tables, removed when time is
  up. Agents can ask for one too.
- **Metrics boards**: queries as figures, tables and charts, with inputs that
  feed them, refreshed on a timer if you like. An agent can build one.
- **Safe mode** per connection, SSH tunnels, TLS, passwords in the system
  keychain, and themes.

Everything it does is listed in [docs/features.md](docs/features.md).

## Get it

Download the [latest release](https://github.com/Mujhtech/tableminus/releases/latest)
for Apple Silicon or Intel Macs: a disk image, signed and notarized. To build
from source (Rust 1.100+):

```sh
cargo run -- samples/demo.sqlite   # open the sample database
scripts/bundle.sh                  # build dist/TableMinus.app
```

macOS is the main platform. Linux and Windows builds are newer; see
[docs/development.md](docs/development.md#linux-and-windows).

## Docs

- [Features](docs/features.md): every engine, screen and shortcut
- [Development](docs/development.md): building, tests, scripted runs and screenshots
- [Architecture](docs/architecture.md): the crates and what each does
- [Releasing](docs/release.md): tags, builds, signing and notarization
- [Roadmap](docs/roadmap.md): the goal and what's left

TableMinus started as a way to learn GPUI (through
[gpui-kit](https://gpui-kit.com)) by building a TablePlus-style client.

## License

[MIT](LICENSE). To report a security problem, see [SECURITY.md](SECURITY.md).
