//! Indexes made, changed and dropped, with what each engine lets an index
//! say past its name and columns: PostgreSQL's method, key order, operator
//! classes and collations, `INCLUDE` columns, condition, storage parameters
//! and comment; MySQL's index type, key order, prefix lengths and comment;
//! SQLite's key order, collations and condition.

use tm_core::{Dialect, IndexInfo, IndexKey, TableInfo};

use crate::{SchemaError, drop_index, json_key, mongo_collection, refuse};

/// What an index can say on an engine, past its name, keys and uniqueness.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IndexFeatures {
    /// The methods to pick from, the default first. Empty: no choice.
    pub methods: &'static [&'static str],
    pub descending: bool,
    /// `NULLS FIRST` or `LAST` on a key.
    pub nulls_order: bool,
    pub opclass: bool,
    pub collation: bool,
    /// A prefix length on a key (MySQL).
    pub length: bool,
    pub expressions: bool,
    pub include: bool,
    pub predicate: bool,
    pub params: bool,
    pub nulls_not_distinct: bool,
    pub comment: bool,
}

pub fn index_features(d: Dialect) -> IndexFeatures {
    match d {
        Dialect::Postgres => IndexFeatures {
            methods: &["btree", "hash", "gist", "spgist", "gin", "brin"],
            descending: true,
            nulls_order: true,
            opclass: true,
            collation: true,
            length: false,
            expressions: true,
            include: true,
            predicate: true,
            params: true,
            nulls_not_distinct: true,
            comment: true,
        },
        Dialect::Mysql => IndexFeatures {
            methods: &["BTREE", "HASH", "FULLTEXT", "SPATIAL"],
            descending: true,
            length: true,
            expressions: true,
            comment: true,
            ..IndexFeatures::default()
        },
        Dialect::Sqlite => IndexFeatures {
            descending: true,
            collation: true,
            expressions: true,
            predicate: true,
            ..IndexFeatures::default()
        },
        _ => IndexFeatures::default(),
    }
}

/// The statements that make `index` on `table`: its `CREATE INDEX`, then on
/// PostgreSQL its comment.
pub fn make_index(d: Dialect, table: &TableInfo, index: &IndexInfo) -> Result<Vec<String>, SchemaError> {
    let name = index.name.trim();
    if name.is_empty() {
        return refuse("an index needs a name");
    }
    if index.columns.iter().all(|c| c.trim().is_empty()) {
        return refuse("an index needs at least one column");
    }
    supported(d, index)?;
    let t = d.qualified(table);
    let unique = if index.unique { "UNIQUE " } else { "" };
    let keys = keys_sql(d, index)?;
    let statement = match d {
        Dialect::Mongo => {
            let keys = (index.columns.iter().enumerate())
                .map(|(ix, c)| format!("{}: {}", json_key(c), if index.key(ix).descending { -1 } else { 1 }))
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "{}.createIndex({{{keys}}}, {{name: {}, unique: {}}})",
                mongo_collection(table),
                json_key(name),
                index.unique
            )
        }
        Dialect::Cassandra if index.columns.len() > 1 || index.unique => {
            return refuse("Cassandra indexes cover one column and aren't unique");
        }
        Dialect::ClickHouse | Dialect::BigQuery | Dialect::Snowflake | Dialect::Redis => {
            return refuse("this engine has no CREATE INDEX");
        }
        Dialect::Mysql => {
            let (kind, rest) = mysql_parts(d, index, &keys)?;
            format!("CREATE {kind} {} ON {t} {rest}", d.quote_ident(name))
        }
        Dialect::Postgres => {
            let mut sql = format!("CREATE {unique}INDEX {} ON {t}", d.quote_ident(name));
            if let Some(method) = method(d, index)? {
                sql.push_str(&format!(" USING {method}"));
            }
            sql.push_str(&format!(" ({keys})"));
            if !index.include.is_empty() {
                sql.push_str(&format!(" INCLUDE ({})", list(d, &index.include)));
            }
            if index.nulls_not_distinct {
                sql.push_str(" NULLS NOT DISTINCT");
            }
            if !index.params.is_empty() {
                sql.push_str(&format!(" WITH ({})", params_sql(&index.params)?.join(", ")));
            }
            if let Some(predicate) = predicate(index) {
                sql.push_str(&format!(" WHERE {predicate}"));
            }
            sql
        }
        _ => {
            let mut sql = format!("CREATE {unique}INDEX {} ON {t} ({keys})", d.quote_ident(name));
            if let Some(predicate) = predicate(index) {
                sql.push_str(&format!(" WHERE {predicate}"));
            }
            sql
        }
    };
    let mut statements = vec![statement];
    if d == Dialect::Postgres
        && let Some(comment) = comment(index)
    {
        statements.push(format!("COMMENT ON INDEX {} IS {}", index_name(d, table, name), d.quote_str(comment)));
    }
    Ok(statements)
}

/// The statements that make `from` into `to`. PostgreSQL renames an index,
/// sets its storage parameters and comment in place; MySQL renames it in
/// place, and changes the rest by dropping and adding it in one `ALTER
/// TABLE`. Anything else is the index dropped and made again. None when
/// nothing changed.
pub fn alter_index(d: Dialect, table: &TableInfo, from: &IndexInfo, to: &IndexInfo) -> Result<Vec<String>, SchemaError> {
    if from.primary {
        return refuse("the primary key is part of the table; change it with ALTER TABLE");
    }
    let new_name = to.name.trim();
    if new_name.is_empty() {
        return refuse("an index needs a name");
    }
    let reshaped = shape(d, from) != shape(d, to);
    let renamed = from.name != new_name;
    let recommented = comment(from) != comment(to);
    let t = d.qualified(table);
    match d {
        Dialect::Postgres => {
            if reshaped && from.constraint {
                return refuse(format!(
                    "{} belongs to a UNIQUE constraint; only its name, storage parameters and comment change in place",
                    from.name
                ));
            }
            if reshaped {
                let mut statements = vec![drop_index(d, table, &from.name)?];
                statements.extend(make_index(d, table, to)?);
                return Ok(statements);
            }
            supported(d, to)?;
            let mut statements = Vec::new();
            if renamed {
                statements.push(format!(
                    "ALTER INDEX {} RENAME TO {}",
                    index_name(d, table, &from.name),
                    d.quote_ident(new_name)
                ));
            }
            let now = index_name(d, table, new_name);
            let (before, after) = (params_sql(&from.params)?, params_sql(&to.params)?);
            let set: Vec<&String> = after.iter().filter(|p| !before.contains(p)).collect();
            let gone: Vec<&str> = (from.params.iter())
                .map(|p| param_name(p))
                .filter(|name| !to.params.iter().any(|p| param_name(p) == *name))
                .collect();
            if !gone.is_empty() {
                statements.push(format!("ALTER INDEX {now} RESET ({})", gone.join(", ")));
            }
            if !set.is_empty() {
                let set: Vec<&str> = set.iter().map(|p| p.as_str()).collect();
                statements.push(format!("ALTER INDEX {now} SET ({})", set.join(", ")));
            }
            if recommented {
                let text = comment(to).map(|c| d.quote_str(c)).unwrap_or_else(|| "NULL".into());
                statements.push(format!("COMMENT ON INDEX {now} IS {text}"));
            }
            Ok(statements)
        }
        Dialect::Mysql => {
            if !reshaped && !recommented {
                return Ok(if renamed {
                    vec![format!(
                        "ALTER TABLE {t} RENAME INDEX {} TO {}",
                        d.quote_ident(&from.name),
                        d.quote_ident(new_name)
                    )]
                } else {
                    vec![]
                });
            }
            supported(d, to)?;
            let keys = keys_sql(d, to)?;
            let (kind, rest) = mysql_parts(d, to, &keys)?;
            Ok(vec![format!(
                "ALTER TABLE {t} DROP INDEX {}, ADD {kind} {} {rest}",
                d.quote_ident(&from.name),
                d.quote_ident(new_name)
            )])
        }
        _ => {
            if !reshaped && !renamed && !recommented {
                return Ok(vec![]);
            }
            if from.constraint {
                return refuse(format!("{} belongs to the table's UNIQUE constraint", from.name));
            }
            let mut statements = vec![drop_index(d, table, &from.name)?];
            statements.extend(make_index(d, table, to)?);
            Ok(statements)
        }
    }
}

/// The statement that drops `index`: a constraint's index goes with its
/// constraint.
pub fn remove_index(d: Dialect, table: &TableInfo, index: &IndexInfo) -> Result<String, SchemaError> {
    if index.primary {
        return refuse("the primary key is part of the table; change it with ALTER TABLE");
    }
    if index.constraint {
        return match d {
            Dialect::Postgres => Ok(format!(
                "ALTER TABLE {} DROP CONSTRAINT {}",
                d.qualified(table),
                d.quote_ident(&index.name)
            )),
            Dialect::Sqlite => refuse(format!(
                "{} belongs to a UNIQUE constraint in the table's CREATE TABLE, which SQLite can't drop alone",
                index.name
            )),
            _ => drop_index(d, table, &index.name),
        };
    }
    drop_index(d, table, &index.name)
}

/// Storage parameters as typed, `fillfactor = 70, deduplicate_items = off`,
/// each as `name=value`.
pub fn parse_params(text: &str) -> Vec<String> {
    text.split(',')
        .map(|p| match p.split_once('=') {
            Some((name, value)) => format!("{}={}", name.trim(), value.trim()),
            None => p.trim().to_string(),
        })
        .filter(|p| !p.is_empty())
        .collect()
}

/// What makes the index what it is, past its name, storage parameters
/// and comment.
#[derive(PartialEq)]
struct Shape {
    columns: Vec<String>,
    keys: Vec<IndexKey>,
    method: Option<String>,
    unique: bool,
    include: Vec<String>,
    predicate: Option<String>,
    nulls_not_distinct: bool,
}

fn shape(d: Dialect, index: &IndexInfo) -> Shape {
    let default = index_features(d).methods.first().map(|m| m.to_ascii_lowercase());
    Shape {
        columns: index.columns.iter().map(|c| c.trim().to_string()).collect(),
        keys: (0..index.columns.len()).map(|ix| index.key(ix)).collect(),
        method: index.method.as_ref().map(|m| m.trim().to_ascii_lowercase()).or(default),
        unique: index.unique,
        include: index.include.iter().map(|c| c.trim().to_string()).collect(),
        predicate: predicate(index).map(str::to_string),
        nulls_not_distinct: index.nulls_not_distinct,
    }
}

/// Refuses what `d` can't say of an index.
fn supported(d: Dialect, index: &IndexInfo) -> Result<(), SchemaError> {
    let f = index_features(d);
    let keys: Vec<IndexKey> = (0..index.columns.len()).map(|ix| index.key(ix)).collect();
    let lacks = [
        (keys.iter().any(|k| k.expression) && !f.expressions, "expressions as keys"),
        (keys.iter().any(|k| k.descending) && !f.descending, "descending keys"),
        (keys.iter().any(|k| k.nulls.is_some()) && !f.nulls_order, "NULLS FIRST or LAST"),
        (keys.iter().any(|k| k.opclass.is_some()) && !f.opclass, "operator classes"),
        (keys.iter().any(|k| k.collation.is_some()) && !f.collation, "collations on keys"),
        (keys.iter().any(|k| k.length.is_some()) && !f.length, "prefix lengths"),
        (!index.include.is_empty() && !f.include, "INCLUDE columns"),
        (predicate(index).is_some() && !f.predicate, "conditions (partial indexes)"),
        (!index.params.is_empty() && !f.params, "storage parameters"),
        (index.nulls_not_distinct && !f.nulls_not_distinct, "NULLS NOT DISTINCT"),
        (comment(index).is_some() && !f.comment, "comments"),
    ];
    if let Some((_, what)) = lacks.iter().find(|(lacking, _)| *lacking) {
        return refuse(format!("this engine's indexes have no {what}"));
    }
    if index.nulls_not_distinct && !index.unique {
        return refuse("NULLS NOT DISTINCT is for unique indexes");
    }
    Ok(())
}

/// The key list, without its parentheses.
fn keys_sql(d: Dialect, index: &IndexInfo) -> Result<String, SchemaError> {
    let mut keys = Vec::new();
    for (ix, column) in index.columns.iter().enumerate() {
        let column = column.trim();
        if column.is_empty() {
            continue;
        }
        let key = index.key(ix);
        let mut text = if key.expression { format!("({column})") } else { d.quote_ident(column) };
        if let Some(length) = key.length {
            if key.expression {
                return refuse("an expression takes no prefix length");
            }
            text.push_str(&format!("({length})"));
        }
        if let Some(collation) = key.collation.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
            text.push_str(&format!(" COLLATE {}", collation_sql(d, collation)));
        }
        if let Some(opclass) = key.opclass.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
            text.push_str(&format!(" {opclass}"));
        }
        if key.descending {
            text.push_str(" DESC");
        }
        if let Some(nulls) = &key.nulls {
            let nulls = nulls.trim().to_ascii_uppercase();
            if nulls != "FIRST" && nulls != "LAST" {
                return refuse("NULLS goes FIRST or LAST");
            }
            text.push_str(&format!(" NULLS {nulls}"));
        }
        keys.push(text);
    }
    Ok(keys.join(", "))
}

/// MySQL's index kind (`UNIQUE INDEX`, `FULLTEXT INDEX`…) and what follows
/// its name: `ON`'s table aside, the keys, type and comment.
fn mysql_parts(d: Dialect, index: &IndexInfo, keys: &str) -> Result<(String, String), SchemaError> {
    let method = method(d, index)?;
    let special = method.as_deref().filter(|m| matches!(*m, "FULLTEXT" | "SPATIAL"));
    let kind = match (special, index.unique) {
        (Some(kind), true) => return refuse(format!("a {kind} index can't be unique")),
        (Some(kind), false) => format!("{kind} INDEX"),
        (None, true) => "UNIQUE INDEX".into(),
        (None, false) => "INDEX".into(),
    };
    let mut rest = format!("({keys})");
    if let (Some(method), None) = (&method, special) {
        rest.push_str(&format!(" USING {method}"));
    }
    if let Some(comment) = comment(index) {
        rest.push_str(&format!(" COMMENT {}", d.quote_str(comment)));
    }
    Ok((kind, rest))
}

/// The method to name, when it isn't the engine's default.
fn method(d: Dialect, index: &IndexInfo) -> Result<Option<String>, SchemaError> {
    let Some(method) = index.method.as_deref().map(str::trim).filter(|m| !m.is_empty()) else {
        return Ok(None);
    };
    let methods = index_features(d).methods;
    if methods.first().is_some_and(|m| m.eq_ignore_ascii_case(method)) {
        return Ok(None);
    }
    match d {
        // Extensions add their own (pgvector's hnsw, bloom…).
        Dialect::Postgres if method.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') => {
            Ok(Some(method.to_ascii_lowercase()))
        }
        _ => match methods.iter().find(|m| m.eq_ignore_ascii_case(method)) {
            Some(known) => Ok(Some(known.to_string())),
            None => refuse(format!("this engine has no {method} index")),
        },
    }
}

/// `COLLATE`'s name: PostgreSQL's are quoted (they're case-sensitive), as
/// is any that isn't a plain word; one already quoted or qualified stays
/// as typed.
fn collation_sql(d: Dialect, collation: &str) -> String {
    let plain = collation.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if collation.contains(['"', '.']) || (plain && d != Dialect::Postgres) {
        collation.to_string()
    } else {
        d.quote_ident(collation)
    }
}

pub(crate) fn params_sql(params: &[String]) -> Result<Vec<String>, SchemaError> {
    params
        .iter()
        .map(|p| {
            let name = param_name(p);
            if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.') {
                return refuse(format!("`{p}` isn't a storage parameter, as fillfactor = 70"));
            }
            Ok(match p.split_once('=') {
                Some((_, value)) if !value.trim().is_empty() => format!("{name} = {}", value.trim()),
                _ => name.to_string(),
            })
        })
        .collect()
}

pub(crate) fn param_name(param: &str) -> &str {
    param.split_once('=').map_or(param, |(name, _)| name).trim()
}

fn predicate(index: &IndexInfo) -> Option<&str> {
    index.predicate.as_deref().map(str::trim).filter(|p| !p.is_empty())
}

fn comment(index: &IndexInfo) -> Option<&str> {
    index.comment.as_deref().filter(|c| !c.trim().is_empty())
}

fn list(d: Dialect, columns: &[String]) -> String {
    columns.iter().map(|c| d.quote_ident(c.trim())).collect::<Vec<_>>().join(", ")
}

/// A PostgreSQL index by name, in its table's schema.
fn index_name(d: Dialect, table: &TableInfo, name: &str) -> String {
    match &table.schema {
        Some(schema) => format!("{}.{}", d.quote_ident(schema), d.quote_ident(name)),
        None => d.quote_ident(name),
    }
}

#[cfg(test)]
mod tests {
    use tm_core::{Dialect, IndexInfo, IndexKey, TableInfo};

    use super::{alter_index, make_index, parse_params, remove_index};

    fn table() -> TableInfo {
        TableInfo { schema: Some("app".into()), ..TableInfo::new("people") }
    }

    fn plain(name: &str, columns: &[&str]) -> IndexInfo {
        IndexInfo { name: name.into(), columns: columns.iter().map(|c| c.to_string()).collect(), ..Default::default() }
    }

    fn desc() -> IndexKey {
        IndexKey { descending: true, ..Default::default() }
    }

    #[test]
    fn postgres_indexes_say_all_they_hold() {
        let index = IndexInfo {
            unique: true,
            method: Some("btree".into()),
            keys: vec![
                IndexKey { expression: true, ..Default::default() },
                IndexKey { collation: Some("C".into()), opclass: Some("text_pattern_ops".into()), ..Default::default() },
                IndexKey { nulls: Some("last".into()), ..desc() },
            ],
            include: vec!["email".into()],
            predicate: Some(" gone IS NULL ".into()),
            params: parse_params("fillfactor = 70, deduplicate_items=off"),
            nulls_not_distinct: true,
            comment: Some("Live people".into()),
            ..plain("live", &["lower(name)", "country", "born"])
        };
        assert_eq!(
            make_index(Dialect::Postgres, &table(), &index).unwrap(),
            [
                "CREATE UNIQUE INDEX \"live\" ON \"app\".\"people\" ((lower(name)), \"country\" COLLATE \"C\" \
                 text_pattern_ops, \"born\" DESC NULLS LAST) INCLUDE (\"email\") NULLS NOT DISTINCT \
                 WITH (fillfactor = 70, deduplicate_items = off) WHERE gone IS NULL",
                "COMMENT ON INDEX \"app\".\"live\" IS 'Live people'",
            ]
        );
        let gin = IndexInfo { method: Some("gin".into()), ..plain("tags", &["tags"]) };
        assert_eq!(
            make_index(Dialect::Postgres, &table(), &gin).unwrap(),
            ["CREATE INDEX \"tags\" ON \"app\".\"people\" USING gin (\"tags\")"]
        );
        let odd = IndexInfo { method: Some("gin; DROP".into()), ..plain("tags", &["tags"]) };
        assert!(make_index(Dialect::Postgres, &table(), &odd).is_err());
        let loose = IndexInfo { nulls_not_distinct: true, ..plain("n", &["name"]) };
        assert!(make_index(Dialect::Postgres, &table(), &loose).is_err());
    }

    #[test]
    fn mysql_and_sqlite_indexes_say_what_they_can() {
        let mysql = IndexInfo {
            method: Some("HASH".into()),
            keys: vec![IndexKey { length: Some(10), ..Default::default() }, desc()],
            comment: Some("it's here".into()),
            ..plain("by_name", &["name", "born"])
        };
        let t = TableInfo::new("people");
        assert_eq!(
            make_index(Dialect::Mysql, &t, &mysql).unwrap(),
            ["CREATE INDEX `by_name` ON `people` (`name`(10), `born` DESC) USING HASH COMMENT 'it''s here'"]
        );
        let text = IndexInfo { method: Some("fulltext".into()), ..plain("words", &["bio"]) };
        assert_eq!(make_index(Dialect::Mysql, &t, &text).unwrap(), ["CREATE FULLTEXT INDEX `words` ON `people` (`bio`)"]);
        assert!(make_index(Dialect::Mysql, &t, &IndexInfo { unique: true, ..text }).is_err());
        let partial = IndexInfo { predicate: Some("gone IS NULL".into()), ..plain("live", &["name"]) };
        assert!(make_index(Dialect::Mysql, &t, &partial).is_err());

        let sqlite = IndexInfo {
            keys: vec![IndexKey { collation: Some("NOCASE".into()), ..desc() }],
            ..partial
        };
        assert_eq!(
            make_index(Dialect::Sqlite, &t, &sqlite).unwrap(),
            ["CREATE INDEX \"live\" ON \"people\" (\"name\" COLLATE NOCASE DESC) WHERE gone IS NULL"]
        );
    }

    #[test]
    fn changes_happen_in_place_where_they_can() {
        let t = table();
        let from = IndexInfo {
            params: vec!["fillfactor=70".into(), "deduplicate_items=off".into()],
            comment: Some("old".into()),
            method: Some("btree".into()),
            ..plain("by_name", &["name"])
        };
        // A name, parameters and comment change in place.
        let to = IndexInfo {
            name: "people_name".into(),
            params: vec!["fillfactor=80".into()],
            comment: None,
            method: None,
            ..from.clone()
        };
        assert_eq!(
            alter_index(Dialect::Postgres, &t, &from, &to).unwrap(),
            [
                "ALTER INDEX \"app\".\"by_name\" RENAME TO \"people_name\"",
                "ALTER INDEX \"app\".\"people_name\" RESET (deduplicate_items)",
                "ALTER INDEX \"app\".\"people_name\" SET (fillfactor = 80)",
                "COMMENT ON INDEX \"app\".\"people_name\" IS NULL",
            ]
        );
        assert!(alter_index(Dialect::Postgres, &t, &from, &from).unwrap().is_empty());
        // Its keys don't: it's made again.
        let wider = IndexInfo { columns: vec!["name".into(), "born".into()], ..from.clone() };
        assert_eq!(
            alter_index(Dialect::Postgres, &t, &from, &wider).unwrap(),
            [
                "DROP INDEX \"app\".\"by_name\"",
                "CREATE INDEX \"by_name\" ON \"app\".\"people\" (\"name\", \"born\") WITH (fillfactor = 70, \
                 deduplicate_items = off)",
                "COMMENT ON INDEX \"app\".\"by_name\" IS 'old'",
            ]
        );
        let owned = IndexInfo { constraint: true, unique: true, ..plain("people_email_key", &["email"]) };
        let renamed = IndexInfo { name: "email_once".into(), ..owned.clone() };
        assert_eq!(alter_index(Dialect::Postgres, &t, &owned, &renamed).unwrap().len(), 1);
        assert!(alter_index(Dialect::Postgres, &t, &owned, &IndexInfo { unique: false, ..owned.clone() }).is_err());
        assert_eq!(
            remove_index(Dialect::Postgres, &t, &owned).unwrap(),
            "ALTER TABLE \"app\".\"people\" DROP CONSTRAINT \"people_email_key\""
        );
        assert!(remove_index(Dialect::Sqlite, &t, &owned).is_err());

        let m = TableInfo::new("people");
        let from = IndexInfo { method: Some("BTREE".into()), ..plain("by_name", &["name"]) };
        let to = IndexInfo { name: "people_name".into(), ..from.clone() };
        assert_eq!(
            alter_index(Dialect::Mysql, &m, &from, &to).unwrap(),
            ["ALTER TABLE `people` RENAME INDEX `by_name` TO `people_name`"]
        );
        let to = IndexInfo { unique: true, comment: Some("one each".into()), ..to };
        assert_eq!(
            alter_index(Dialect::Mysql, &m, &from, &to).unwrap(),
            ["ALTER TABLE `people` DROP INDEX `by_name`, ADD UNIQUE INDEX `people_name` (`name`) COMMENT 'one each'"]
        );
        let to = IndexInfo { keys: vec![desc()], ..from.clone() };
        assert_eq!(
            alter_index(Dialect::Sqlite, &m, &from, &to).unwrap(),
            ["DROP INDEX \"by_name\"", "CREATE INDEX \"by_name\" ON \"people\" (\"name\" DESC)"]
        );
        let primary = IndexInfo { primary: true, ..from };
        assert!(alter_index(Dialect::Mysql, &m, &primary, &primary).is_err());
    }

    /// Made, changed and read back from a real server, when
    /// `TM_TEST_POSTGRES` holds its URL.
    #[test]
    fn indexes_round_trip_on_postgres() {
        let Ok(url) = std::env::var("TM_TEST_POSTGRES") else {
            return;
        };
        let db = tm_connect::connect(&tm_core::ConnectionConfig::from_url(&url).unwrap()).unwrap();
        db.execute("DROP TABLE IF EXISTS tm_schema_indexes").unwrap();
        db.execute("CREATE TABLE tm_schema_indexes (id int PRIMARY KEY, name text, country text, gone date)").unwrap();
        let t = TableInfo { schema: Some("public".into()), ..TableInfo::new("tm_schema_indexes") };
        let index = IndexInfo {
            unique: true,
            keys: vec![
                IndexKey { expression: true, ..Default::default() },
                IndexKey { collation: Some("C".into()), opclass: Some("text_pattern_ops".into()), ..desc() },
            ],
            include: vec!["id".into()],
            predicate: Some("gone IS NULL".into()),
            params: vec!["fillfactor=70".into()],
            nulls_not_distinct: true,
            comment: Some("Live people".into()),
            ..plain("tm_live", &["lower(name)", "country"])
        };
        for sql in make_index(Dialect::Postgres, &t, &index).unwrap() {
            db.execute(&sql).unwrap_or_else(|e| panic!("{e:#}\n{sql}"));
        }
        let read = |name: &str| db.indexes(&t).unwrap().into_iter().find(|i| i.name == name).unwrap();
        let made = read("tm_live");
        assert_eq!(
            (made.columns.clone(), made.keys_text(), made.include.clone(), made.predicate.clone()),
            (
                index.columns.clone(),
                "lower(name), country COLLATE C text_pattern_ops DESC".to_string(),
                index.include.clone(),
                Some("gone IS NULL".to_string())
            )
        );
        assert!(made.nulls_not_distinct && made.unique && made.comment.as_deref() == Some("Live people"));
        // Read back, it changes nothing; renamed and given new parameters,
        // it changes in place.
        assert_eq!(alter_index(Dialect::Postgres, &t, &made, &made).unwrap(), Vec::<String>::new());
        let to = IndexInfo { name: "tm_live2".into(), params: vec!["fillfactor=90".into()], comment: None, ..made.clone() };
        let statements = alter_index(Dialect::Postgres, &t, &made, &to).unwrap();
        assert!(statements.iter().all(|s| !s.starts_with("DROP")), "{statements:?}");
        db.execute_in_transaction(&statements).unwrap();
        let now = read("tm_live2");
        assert_eq!((now.params.clone(), now.comment.clone()), (vec!["fillfactor=90".to_string()], None));
        // A key more, and it's made again.
        let to = IndexInfo { columns: vec!["lower(name)".into(), "country".into(), "gone".into()], ..now.clone() };
        db.execute_in_transaction(&alter_index(Dialect::Postgres, &t, &now, &to).unwrap()).unwrap();
        assert_eq!(read("tm_live2").columns.len(), 3);
        db.execute(&remove_index(Dialect::Postgres, &t, &to).unwrap()).unwrap();
        db.execute("DROP TABLE tm_schema_indexes").unwrap();
    }

    /// Made, changed and read back from MySQL 8, when `TM_TEST_MYSQL`
    /// holds its URL.
    #[test]
    fn indexes_round_trip_on_mysql() {
        let Ok(url) = std::env::var("TM_TEST_MYSQL") else {
            return;
        };
        let db = tm_connect::connect(&tm_core::ConnectionConfig::from_url(&url).unwrap()).unwrap();
        db.execute("DROP TABLE IF EXISTS tm_schema_indexes").unwrap();
        db.execute("CREATE TABLE tm_schema_indexes (id INT PRIMARY KEY, name VARCHAR(200), email VARCHAR(200), born DATE)")
            .unwrap();
        let t = TableInfo::new("tm_schema_indexes");
        let index = IndexInfo {
            keys: vec![IndexKey { length: Some(10), ..Default::default() }, desc()],
            comment: Some("Lookups".into()),
            ..plain("by_name", &["name", "born"])
        };
        let lower = IndexInfo { keys: vec![IndexKey { expression: true, ..Default::default() }], ..plain("by_email", &["lower(email)"]) };
        for sql in make_index(Dialect::Mysql, &t, &index).unwrap().into_iter().chain(make_index(Dialect::Mysql, &t, &lower).unwrap()) {
            db.execute(&sql).unwrap_or_else(|e| panic!("{e:#}\n{sql}"));
        }
        let read = |name: &str| db.indexes(&t).unwrap().into_iter().find(|i| i.name == name).unwrap();
        let made = read("by_name");
        assert_eq!((made.keys_text(), made.comment.clone()), ("name(10), born DESC".to_string(), Some("Lookups".to_string())));
        let by_email = read("by_email");
        assert!(by_email.key(0).expression, "{by_email:?}");
        assert!(alter_index(Dialect::Mysql, &t, &made, &made).unwrap().is_empty());
        // Renamed in place; made unique, dropped and added in one statement.
        let renamed = IndexInfo { name: "people_name".into(), ..made.clone() };
        db.execute(&alter_index(Dialect::Mysql, &t, &made, &renamed).unwrap()[0]).unwrap();
        let now = read("people_name");
        let unique = IndexInfo { unique: true, comment: None, ..now.clone() };
        let statements = alter_index(Dialect::Mysql, &t, &now, &unique).unwrap();
        assert_eq!(statements.len(), 1);
        db.execute(&statements[0]).unwrap_or_else(|e| panic!("{e:#}\n{}", statements[0]));
        let now = read("people_name");
        assert!(now.unique && now.comment.is_none() && now.keys_text() == "name(10), born DESC", "{now:?}");
        // An expression index read back is made again as it was.
        let again = IndexInfo { name: "by_email2".into(), ..by_email.clone() };
        for sql in alter_index(Dialect::Mysql, &t, &by_email, &again).unwrap() {
            db.execute(&sql).unwrap_or_else(|e| panic!("{e:#}\n{sql}"));
        }
        assert!(read("by_email2").key(0).expression);
        db.execute(&remove_index(Dialect::Mysql, &t, &now).unwrap()).unwrap();
        db.execute("DROP TABLE tm_schema_indexes").unwrap();
    }
}
