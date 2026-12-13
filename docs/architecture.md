# Architecture

A Cargo workspace, one crate per concern (what each owns is in the table in
[roadmap.md](roadmap.md#workspace)):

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
