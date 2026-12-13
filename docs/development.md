# Development

## Build and run

Needs Rust 1.100+ (pinned in `rust-toolchain.toml`). The first build compiles
DuckDB's C++ (a few minutes); `cargo build --no-default-features --features …`
on `tm-connect` leaves drivers out.

```sh
cargo run                               # connections screen
cargo run -- samples/demo.sqlite        # open a SQLite file directly
cargo test --workspace                  # every crate's tests
scripts/bundle.sh                       # dist/TableMinus.app, icon, ad-hoc signature
```

## macOS app bundle and icon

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

## Linux and Windows

The workspace builds and its tests pass on Linux. On Debian or Ubuntu it
needs these packages first:

```sh
sudo apt-get install cmake clang pkg-config libssl-dev libfontconfig-dev \
  libfreetype-dev libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev \
  libx11-xcb-dev libxcb1-dev libvulkan-dev libasound2-dev libzstd-dev libdbus-1-dev
```

Windows builds with the MSVC toolchain. The app follows the system it runs
on: Ctrl where macOS has ⌘, a menu bar in each window, and on Linux desktops
that leave the frame to the app (GNOME on Wayland), window buttons of its
own. The **Platforms** workflow (`.github/workflows/platforms.yml`, run by
hand from the Actions tab) checks and tests the workspace on both.

## Tests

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

## Scripted runs and screenshots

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
