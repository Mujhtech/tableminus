//! The SQL a query tab opens with to make a view, or to change one: views
//! are edited as text, then run.

use tm_core::{Dialect, TableInfo};

use crate::ddl::tokens;

/// Whether `d` has views to make or change.
pub fn makes_views(d: Dialect) -> bool {
    d.is_sql() && d != Dialect::Cassandra
}

/// A view on `from` to start from, named after it.
pub fn new_view(d: Dialect, from: &TableInfo) -> String {
    let view = TableInfo { schema: from.schema.clone(), ..TableInfo::new(format!("{}_view", from.name)) };
    format!("CREATE VIEW {} AS\nSELECT *\nFROM {};", d.qualified(&view), d.qualified(from))
}

/// `ddl`, the `CREATE VIEW` the server gave for `view`, as a statement that
/// replaces it: `CREATE OR REPLACE`, or `CREATE OR ALTER` on SQL Server.
/// SQLite and materialized views can't be replaced: they're dropped first.
pub fn edit_view(d: Dialect, view: &TableInfo, ddl: &str) -> String {
    let ddl = ddl.trim().trim_end_matches(';').trim_end();
    let ts = tokens(ddl);
    let Some(create) = ts.iter().position(|t| t.word(ddl, "CREATE")) else {
        return format!("{ddl};");
    };
    // MySQL puts ALGORITHM, DEFINER and SQL SECURITY between the two.
    let Some(at) = ts[create..].iter().take(16).position(|t| t.word(ddl, "VIEW")) else {
        return format!("{ddl};");
    };
    let between = &ts[create + 1..create + at];
    if between.iter().any(|t| t.word(ddl, "MATERIALIZED")) {
        return format!(
            "-- A materialized view can't be replaced: it's dropped, with its indexes, and made again.\n\
             DROP MATERIALIZED VIEW IF EXISTS {};\n\n{ddl};",
            d.qualified(view)
        );
    }
    if d == Dialect::Sqlite {
        return format!("DROP VIEW IF EXISTS {};\n\n{ddl};", d.qualified(view));
    }
    if between.first().is_some_and(|t| t.word(ddl, "OR")) {
        return format!("{ddl};");
    }
    let or = if d == Dialect::SqlServer { " OR ALTER" } else { " OR REPLACE" };
    let after = ts[create].end;
    format!("{}{or}{};", &ddl[..after], &ddl[after..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn views_are_replaced_as_each_engine_can() {
        let v = TableInfo { schema: Some("public".into()), ..TableInfo::new("v") };
        assert_eq!(
            edit_view(Dialect::Postgres, &v, "CREATE VIEW \"public\".\"v\" AS\n SELECT 1;"),
            "CREATE OR REPLACE VIEW \"public\".\"v\" AS\n SELECT 1;"
        );
        assert_eq!(
            edit_view(Dialect::Mysql, &v, "CREATE ALGORITHM=UNDEFINED DEFINER=`root`@`%` VIEW `v` AS select 1"),
            "CREATE OR REPLACE ALGORITHM=UNDEFINED DEFINER=`root`@`%` VIEW `v` AS select 1;"
        );
        assert_eq!(
            edit_view(Dialect::SqlServer, &v, "-- totals\ncreate view dbo.v as select 1"),
            "-- totals\ncreate OR ALTER view dbo.v as select 1;"
        );
        let oracle = "\n  CREATE OR REPLACE FORCE EDITIONABLE VIEW \"S\".\"V\" (\"A\") AS SELECT 1 FROM dual";
        assert_eq!(edit_view(Dialect::Oracle, &v, oracle), format!("{};", oracle.trim()));
        assert_eq!(
            edit_view(Dialect::Sqlite, &TableInfo::new("v"), "CREATE VIEW v AS SELECT 1"),
            "DROP VIEW IF EXISTS \"v\";\n\nCREATE VIEW v AS SELECT 1;"
        );
        let materialized = edit_view(Dialect::Postgres, &v, "CREATE MATERIALIZED VIEW \"public\".\"v\" AS\n SELECT 1");
        let dropped = "DROP MATERIALIZED VIEW IF EXISTS \"public\".\"v\";\n\nCREATE MATERIALIZED VIEW";
        assert!(materialized.contains(dropped), "{materialized}");
    }

    #[test]
    fn a_new_view_reads_its_table() {
        let orders = TableInfo { schema: Some("shop".into()), ..TableInfo::new("orders") };
        assert_eq!(
            new_view(Dialect::Postgres, &orders),
            "CREATE VIEW \"shop\".\"orders_view\" AS\nSELECT *\nFROM \"shop\".\"orders\";"
        );
    }
}
