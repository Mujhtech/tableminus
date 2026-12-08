//! CHECK constraints added to a table that exists, or dropped from it.
//! SQLite makes the table again with the check in its `CREATE TABLE`, or
//! out of it, as it does for foreign keys.

use tm_core::{CheckInfo, Dialect, TableInfo, check_condition};

use crate::{
    SchemaError,
    ddl::{Token, body, split_ddl, tokens},
    foreign::{Rebuild, no_ddl, sqlite_rebuild, with_key},
    refuse,
};

/// Whether checks can be added to, and dropped from, a table `d` has made.
pub fn alters_checks(d: Dialect) -> bool {
    matches!(d, Dialect::Sqlite | Dialect::Postgres | Dialect::Mysql | Dialect::SqlServer | Dialect::Oracle)
}

/// The statements that add a check of `condition`, named `name` unless
/// that's empty, to `table`. SQLite needs `rebuild`.
pub fn add_check(
    d: Dialect,
    table: &TableInfo,
    name: &str,
    condition: &str,
    rebuild: Option<&Rebuild>,
) -> Result<Vec<String>, SchemaError> {
    let condition = condition.trim().trim_end_matches(';').trim();
    if condition.is_empty() {
        return refuse("a check needs a condition");
    }
    let named = match name.trim() {
        "" => String::new(),
        name => format!("CONSTRAINT {} ", d.quote_ident(name)),
    };
    let check = format!("{named}CHECK ({condition})");
    match d {
        Dialect::Sqlite => {
            let rebuild = rebuild.ok_or_else(no_ddl)?;
            let (create, indexes) = split_ddl(rebuild.ddl)?;
            sqlite_rebuild(table, &with_key(&create, &check)?, &indexes, rebuild)
        }
        _ if alters_checks(d) => Ok(vec![format!("ALTER TABLE {} ADD {check}", d.qualified(table))]),
        Dialect::DuckDb => refuse("DuckDB sets checks only as it creates a table"),
        _ => refuse("this engine has no CHECK constraints"),
    }
}

/// The statements that drop `check` from `table`. SQLite needs `rebuild`,
/// and finds the check by its condition (and name, when it has one).
pub fn drop_check(
    d: Dialect,
    table: &TableInfo,
    check: &CheckInfo,
    rebuild: Option<&Rebuild>,
) -> Result<Vec<String>, SchemaError> {
    match d {
        Dialect::Sqlite => {
            let rebuild = rebuild.ok_or_else(no_ddl)?;
            let (create, indexes) = split_ddl(rebuild.ddl)?;
            sqlite_rebuild(table, &without_check(&create, check)?, &indexes, rebuild)
        }
        Dialect::DuckDb => refuse("DuckDB can't drop a check from a table"),
        _ if !alters_checks(d) => refuse("this engine has no CHECK constraints"),
        _ if check.name.is_empty() => refuse("the check has no name to drop it by"),
        _ => Ok(vec![format!("ALTER TABLE {} DROP CONSTRAINT {}", d.qualified(table), d.quote_ident(&check.name))]),
    }
}

/// `create` without `check`: a table constraint, with the comma before it,
/// or a column's `[CONSTRAINT name] CHECK (…)`.
fn without_check(create: &str, check: &CheckInfo) -> Result<String, SchemaError> {
    let body = body(create)?;
    let all = tokens(create);
    for (ix, item) in body.items.iter().enumerate() {
        let ts: Vec<&Token> = all.iter().filter(|t| t.start >= item.start && t.end <= item.end).collect();
        let mut depth = 0;
        for (k, t) in ts.iter().enumerate() {
            if t.is(create, "(") || t.is(create, ")") {
                depth += if t.is(create, "(") { 1 } else { -1 };
                continue;
            }
            if depth != 0 || !t.word(create, "CHECK") || !ts.get(k + 1).is_some_and(|t| t.is(create, "(")) {
                continue;
            }
            let mut inner = 0;
            let Some(close) = ts[k + 1..]
                .iter()
                .position(|t| {
                    inner += if t.is(create, "(") { 1 } else if t.is(create, ")") { -1 } else { 0 };
                    inner == 0
                })
                .map(|at| at + k + 1)
            else {
                continue;
            };
            let named = k >= 2 && ts[k - 2].word(create, "CONSTRAINT");
            let name = if named { ts[k - 1].name(create) } else { String::new() };
            if check_condition(&create[ts[k + 1].start..ts[close].end]) != check.expression || name != check.name {
                continue;
            }
            let start = if named { k - 2 } else { k };
            if start == 0 && close == ts.len() - 1 {
                // The whole item, with the comma before it (or, first, after).
                let (from, to) = match ix {
                    0 => (item.start, body.items.get(1).map_or(item.end, |next| next.start)),
                    _ => (body.items[ix - 1].end, item.end),
                };
                return Ok(format!("{}{}", &create[..from], &create[to..]));
            }
            let from = if start > 0 { ts[start - 1].end } else { ts[start].start };
            return Ok(format!("{}{}", &create[..from], &create[ts[close].end..]));
        }
    }
    refuse(format!("the check {} wasn't found in the table's CREATE TABLE", check.expression))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(name: &str, expression: &str) -> CheckInfo {
        CheckInfo { name: name.into(), expression: expression.into(), column: None }
    }

    #[test]
    fn engines_alter_their_checks() {
        let orders = TableInfo::new("orders");
        assert_eq!(
            add_check(Dialect::Postgres, &orders, "positive", "total > 0;", None).unwrap(),
            ["ALTER TABLE \"orders\" ADD CONSTRAINT \"positive\" CHECK (total > 0)"]
        );
        assert_eq!(add_check(Dialect::Mysql, &orders, "", "total > 0", None).unwrap(), [
            "ALTER TABLE `orders` ADD CHECK (total > 0)"
        ]);
        assert_eq!(
            drop_check(Dialect::SqlServer, &orders, &check("positive", "[total]>(0)"), None).unwrap(),
            ["ALTER TABLE [orders] DROP CONSTRAINT [positive]"]
        );
        assert!(add_check(Dialect::Postgres, &orders, "x", "  ", None).is_err());
        assert!(drop_check(Dialect::Postgres, &orders, &check("", "total > 0"), None).is_err());
        assert!(add_check(Dialect::DuckDb, &orders, "x", "total > 0", None).is_err());
    }

    const ORDERS: &str = "CREATE TABLE orders (id INTEGER PRIMARY KEY, \
        total REAL CHECK (total > 0) NOT NULL, \
        qty INT CONSTRAINT qty_ok CHECK (qty BETWEEN 1 AND 10), \
        CONSTRAINT cheap CHECK (total < 100), \
        CHECK (qty <> 3));\n\
        CREATE INDEX orders_total ON orders (total);";

    fn rebuilt(statements: &[String]) -> &str {
        statements[0].strip_prefix("CREATE TABLE \"orders__rebuilt\" ").unwrap()
    }

    #[test]
    fn sqlite_makes_the_table_again_without_a_check() {
        let orders = TableInfo::new("orders");
        let columns = ["id".to_string(), "total".into(), "qty".into()];
        let rebuild = Rebuild { ddl: ORDERS, columns: &columns, triggers: &[] };
        let drop = |c: CheckInfo| drop_check(Dialect::Sqlite, &orders, &c, Some(&rebuild)).unwrap();
        assert_eq!(
            rebuilt(&drop(check("", "total > 0"))),
            "(id INTEGER PRIMARY KEY, total REAL NOT NULL, qty INT CONSTRAINT qty_ok CHECK (qty BETWEEN 1 AND 10), \
             CONSTRAINT cheap CHECK (total < 100), CHECK (qty <> 3))"
        );
        assert_eq!(
            rebuilt(&drop(check("qty_ok", "qty BETWEEN 1 AND 10"))),
            "(id INTEGER PRIMARY KEY, total REAL CHECK (total > 0) NOT NULL, qty INT, \
             CONSTRAINT cheap CHECK (total < 100), CHECK (qty <> 3))"
        );
        assert_eq!(
            rebuilt(&drop(check("cheap", "total < 100"))),
            "(id INTEGER PRIMARY KEY, total REAL CHECK (total > 0) NOT NULL, \
             qty INT CONSTRAINT qty_ok CHECK (qty BETWEEN 1 AND 10), CHECK (qty <> 3))"
        );
        let statements = drop(check("", "qty <> 3"));
        assert!(rebuilt(&statements).ends_with("CONSTRAINT cheap CHECK (total < 100))"));
        assert_eq!(statements.last().unwrap(), "CREATE INDEX orders_total ON orders (total)");
        assert!(drop_check(Dialect::Sqlite, &orders, &check("", "nope"), Some(&rebuild)).is_err());
        let added = add_check(Dialect::Sqlite, &orders, "big", "qty < 1000", Some(&rebuild)).unwrap();
        assert!(rebuilt(&added).ends_with("CHECK (qty <> 3), CONSTRAINT \"big\" CHECK (qty < 1000))"));
    }
}
