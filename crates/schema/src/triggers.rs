//! Triggers made from a template in a query tab, edited there from the
//! definition the server gives, and dropped.

use tm_core::{Dialect, TableInfo, TriggerInfo};

use crate::{SchemaError, ddl::tokens, refuse};

/// Whether `d` has triggers on tables.
pub fn makes_triggers(d: Dialect) -> bool {
    matches!(d, Dialect::Sqlite | Dialect::Postgres | Dialect::Mysql | Dialect::SqlServer | Dialect::Oracle)
}

/// A trigger on `table` to start from, in `d`'s own form.
pub fn new_trigger(d: Dialect, table: &TableInfo) -> Option<String> {
    let named = |suffix: &str| {
        let name = TableInfo { schema: table.schema.clone(), ..TableInfo::new(format!("{}_{suffix}", table.name)) };
        d.qualified(&name)
    };
    let (on, trigger) = (d.qualified(table), named("trigger"));
    Some(match d {
        Dialect::Postgres => {
            let function = named("trigger_fn");
            format!(
                "CREATE OR REPLACE FUNCTION {function}() RETURNS trigger\nLANGUAGE plpgsql AS $$\nBEGIN\n  \
                 -- NEW is the row being written; OLD the row before it.\n  RETURN NEW;\nEND\n$$;\n\n\
                 CREATE TRIGGER {}\nBEFORE INSERT OR UPDATE ON {on}\nFOR EACH ROW EXECUTE FUNCTION {function}();",
                d.quote_ident(&format!("{}_trigger", table.name))
            )
        }
        Dialect::Mysql => format!(
            "CREATE TRIGGER {trigger}\nBEFORE INSERT ON {on}\nFOR EACH ROW\nBEGIN\n  \
             -- NEW is the row being written; SET NEW.column = … changes it.\nEND;"
        ),
        Dialect::Sqlite => format!(
            "CREATE TRIGGER {trigger}\nAFTER INSERT ON {on}\nFOR EACH ROW\nBEGIN\n  \
             -- NEW is the row written.\n  SELECT NEW.rowid;\nEND;"
        ),
        Dialect::SqlServer => format!(
            "CREATE TRIGGER {trigger}\nON {on}\nAFTER INSERT, UPDATE\nAS\nBEGIN\n  SET NOCOUNT ON;\n  \
             -- inserted holds the rows written; deleted the rows before.\nEND"
        ),
        Dialect::Oracle => format!(
            "CREATE OR REPLACE TRIGGER {trigger}\nBEFORE INSERT OR UPDATE ON {on}\nFOR EACH ROW\nBEGIN\n  \
             -- :NEW is the row being written; :OLD the row before it.\n  NULL;\nEND;"
        ),
        _ => return None,
    })
}

/// The statement that drops `name`, a trigger on `table`.
pub fn drop_trigger(d: Dialect, table: &TableInfo, name: &str) -> Result<Vec<String>, SchemaError> {
    if !makes_triggers(d) {
        return refuse("this engine has no triggers");
    }
    Ok(vec![match d {
        Dialect::Postgres => format!("DROP TRIGGER {} ON {}", d.quote_ident(name), d.qualified(table)),
        _ => {
            let trigger = TableInfo { schema: table.schema.clone(), ..TableInfo::new(name) };
            format!("DROP TRIGGER {}", d.qualified(&trigger))
        }
    }])
}

/// `trigger`'s definition as statements that replace it: `CREATE OR
/// ALTER` on SQL Server, `CREATE OR REPLACE` on Oracle, and a `DROP` first
/// elsewhere. None when the server gave no definition.
pub fn edit_trigger(d: Dialect, table: &TableInfo, trigger: &TriggerInfo) -> Option<String> {
    let definition = trigger.definition.as_deref()?.trim();
    let ts = tokens(definition);
    let create = ts.iter().position(|t| t.word(definition, "CREATE"));
    let replaces = create.is_some_and(|at| ts.get(at + 1).is_some_and(|t| t.word(definition, "OR")));
    // T-SQL and PL/SQL bodies end with their own END; others need the `;`.
    let end = if definition.ends_with(';') || d == Dialect::SqlServer { "" } else { ";" };
    match (d, create) {
        (Dialect::SqlServer | Dialect::Oracle, Some(at)) if !replaces => {
            let or = if d == Dialect::SqlServer { " OR ALTER" } else { " OR REPLACE" };
            let after = ts[at].end;
            Some(format!("{}{or}{}{end}", &definition[..after], &definition[after..]))
        }
        (Dialect::SqlServer | Dialect::Oracle, _) => Some(format!("{definition}{end}")),
        _ => {
            let drop = drop_trigger(d, table, &trigger.name).ok()?.remove(0);
            let drop = drop.replacen("DROP TRIGGER ", "DROP TRIGGER IF EXISTS ", 1);
            Some(format!("{drop};\n\n{definition}{end}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trigger(name: &str, definition: &str) -> TriggerInfo {
        TriggerInfo { name: name.into(), timing: String::new(), definition: Some(definition.into()) }
    }

    #[test]
    fn triggers_are_dropped_and_replaced() {
        let orders = TableInfo { schema: Some("public".into()), ..TableInfo::new("orders") };
        assert_eq!(drop_trigger(Dialect::Postgres, &orders, "touch").unwrap(), [
            "DROP TRIGGER \"touch\" ON \"public\".\"orders\""
        ]);
        let dbo = TableInfo { schema: Some("dbo".into()), ..TableInfo::new("orders") };
        assert_eq!(drop_trigger(Dialect::SqlServer, &dbo, "touch").unwrap(), ["DROP TRIGGER [dbo].[touch]"]);
        assert!(drop_trigger(Dialect::DuckDb, &orders, "touch").is_err());

        let pg = "CREATE TRIGGER touch BEFORE UPDATE ON public.orders FOR EACH ROW EXECUTE FUNCTION f()";
        let pg = trigger("touch", pg);
        assert_eq!(
            edit_trigger(Dialect::Postgres, &orders, &pg).unwrap(),
            "DROP TRIGGER IF EXISTS \"touch\" ON \"public\".\"orders\";\n\n\
             CREATE TRIGGER touch BEFORE UPDATE ON public.orders FOR EACH ROW EXECUTE FUNCTION f();"
        );
        let sqlite = trigger("t", "CREATE TRIGGER t AFTER INSERT ON a BEGIN SELECT 1; END");
        assert_eq!(
            edit_trigger(Dialect::Sqlite, &TableInfo::new("a"), &sqlite).unwrap(),
            "DROP TRIGGER IF EXISTS \"t\";\n\nCREATE TRIGGER t AFTER INSERT ON a BEGIN SELECT 1; END;"
        );
        let mssql = trigger("t", "CREATE TRIGGER dbo.t ON dbo.orders AFTER INSERT AS BEGIN SET NOCOUNT ON; END");
        assert_eq!(
            edit_trigger(Dialect::SqlServer, &dbo, &mssql).unwrap(),
            "CREATE OR ALTER TRIGGER dbo.t ON dbo.orders AFTER INSERT AS BEGIN SET NOCOUNT ON; END"
        );
        assert_eq!(edit_trigger(Dialect::Mysql, &orders, &TriggerInfo { definition: None, ..mssql }), None);
    }

    #[test]
    fn templates_name_the_table() {
        let orders = TableInfo::new("orders");
        let pg = new_trigger(Dialect::Postgres, &orders).unwrap();
        assert!(pg.contains("FUNCTION \"orders_trigger_fn\"()"));
        assert!(pg.contains("BEFORE INSERT OR UPDATE ON \"orders\""));
        assert!(new_trigger(Dialect::Mysql, &orders).unwrap().starts_with("CREATE TRIGGER `orders_trigger`\n"));
        assert_eq!(new_trigger(Dialect::DuckDb, &orders), None);
    }

    /// Each template, edit and drop run as written, views' too, on the
    /// servers `TM_TEST_POSTGRES`, `TM_TEST_MYSQL` and `TM_TEST_SQLSERVER`
    /// name.
    #[test]
    fn views_and_triggers_on_live_servers() {
        for var in ["TM_TEST_POSTGRES", "TM_TEST_MYSQL", "TM_TEST_SQLSERVER"] {
            let Ok(url) = std::env::var(var) else {
                continue;
            };
            let mut config = tm_core::ConnectionConfig::from_url(&url).unwrap();
            config.options.insert("trust_cert".into(), "true".into());
            let db = tm_connect::connect(&config).unwrap();
            let d = db.dialect();
            let schema = match d {
                Dialect::Postgres => Some("public".to_string()),
                Dialect::SqlServer => Some("dbo".into()),
                _ => None,
            };
            let table = TableInfo { schema: schema.clone(), ..TableInfo::new("tm_trig") };
            let view = TableInfo { schema, kind: tm_core::TableKind::View, ..TableInfo::new("tm_trig_view") };
            db.execute(&format!("DROP VIEW IF EXISTS {}", d.qualified(&view))).unwrap();
            db.execute(&format!("DROP TABLE IF EXISTS {}", d.qualified(&table))).unwrap();
            db.execute(&format!("CREATE TABLE {} (id int PRIMARY KEY, n int)", d.qualified(&table))).unwrap();

            db.execute(&new_trigger(d, &table).unwrap()).unwrap();
            let triggers = db.triggers(&table).unwrap();
            assert_eq!(triggers.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(), ["tm_trig_trigger"], "{var}");
            let edit = edit_trigger(d, &table, &triggers[0]).unwrap();
            db.execute(&edit).unwrap_or_else(|err| panic!("{var}: {err}\n{edit}"));
            assert_eq!(db.triggers(&table).unwrap().len(), 1, "{var}");
            for sql in drop_trigger(d, &table, "tm_trig_trigger").unwrap() {
                db.execute(&sql).unwrap();
            }
            assert!(db.triggers(&table).unwrap().is_empty(), "{var}");

            db.execute(&crate::new_view(d, &table)).unwrap();
            let edit = crate::edit_view(d, &view, &db.ddl(&view).unwrap().unwrap());
            db.execute(&edit).unwrap_or_else(|err| panic!("{var}: {err}\n{edit}"));
            assert!(db.tables().unwrap().iter().any(|t| t.name == "tm_trig_view"), "{var}");
            db.execute(&format!("DROP VIEW {}", d.qualified(&view))).unwrap();
            db.execute(&format!("DROP TABLE {}", d.qualified(&table))).unwrap();
        }
    }
}
