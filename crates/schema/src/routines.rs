//! Functions, procedures, sequences and PostgreSQL's enum types: made
//! from a template in a query tab, as views and triggers are, and dropped.
//! Their definitions open in a query tab to change (the drivers'
//! `object_definition`).

use tm_core::{Dialect, ObjectInfo, ObjectKind, TableInfo};

use crate::{SchemaError, refuse};

/// Whether `d` makes objects of `kind` from a template here.
pub fn makes_objects(d: Dialect, kind: ObjectKind) -> bool {
    use Dialect::*;
    match kind {
        ObjectKind::Function => {
            matches!(d, Postgres | Mysql | SqlServer | Oracle | DuckDb | Snowflake | ClickHouse | BigQuery)
        }
        ObjectKind::Procedure => matches!(d, Postgres | Mysql | SqlServer | Oracle | Snowflake | BigQuery),
        ObjectKind::Sequence => matches!(d, Postgres | SqlServer | Oracle | DuckDb | Snowflake),
        ObjectKind::Type => d == Postgres,
    }
}

/// An object of `kind` to start from, in `schema` when given (else the
/// connection's own), in `d`'s form.
pub fn new_object(d: Dialect, kind: ObjectKind, schema: Option<&str>) -> Option<String> {
    if !makes_objects(d, kind) {
        return None;
    }
    let name = |name: &str| {
        let object = TableInfo { schema: schema.map(String::from), ..TableInfo::new(name) };
        d.qualified(&object)
    };
    let sequence = |name: String| format!("CREATE SEQUENCE {name}\n  START WITH 1\n  INCREMENT BY 1;");
    Some(match (kind, d) {
        (ObjectKind::Function, Dialect::Postgres) => format!(
            "CREATE FUNCTION {}(a integer, b integer)\nRETURNS integer\nLANGUAGE sql\nIMMUTABLE\nAS $$\n  \
             SELECT a + b\n$$;",
            name("new_function")
        ),
        (ObjectKind::Function, Dialect::Mysql) => format!(
            "CREATE FUNCTION {}(a INT, b INT)\nRETURNS INT\nDETERMINISTIC\nRETURN a + b;",
            name("new_function")
        ),
        (ObjectKind::Function, Dialect::SqlServer) => format!(
            "CREATE FUNCTION {}(@a int, @b int)\nRETURNS int\nAS\nBEGIN\n  RETURN @a + @b;\nEND",
            name("new_function")
        ),
        (ObjectKind::Function, Dialect::Oracle) => format!(
            "CREATE OR REPLACE FUNCTION {}(a NUMBER, b NUMBER)\nRETURN NUMBER\nIS\nBEGIN\n  RETURN a + b;\nEND;",
            name("new_function")
        ),
        // DuckDB's functions are macros.
        (ObjectKind::Function, Dialect::DuckDb) => format!("CREATE MACRO {}(a, b) AS a + b;", name("new_function")),
        (ObjectKind::Function, Dialect::Snowflake) => format!(
            "CREATE FUNCTION {}(a NUMBER, b NUMBER)\nRETURNS NUMBER\nAS 'a + b';",
            name("new_function")
        ),
        (ObjectKind::Function, Dialect::ClickHouse) => {
            format!("CREATE FUNCTION {} AS (a, b) -> a + b;", name("new_function"))
        }
        (ObjectKind::Function, Dialect::BigQuery) => format!(
            "CREATE FUNCTION {}(a INT64, b INT64)\nRETURNS INT64\nAS (a + b);",
            name("new_function")
        ),
        (ObjectKind::Procedure, Dialect::Postgres) => format!(
            "-- Run it with CALL {0}();\nCREATE PROCEDURE {0}()\nLANGUAGE plpgsql\nAS $$\nBEGIN\n  \
             RAISE NOTICE 'Ran';\nEND\n$$;",
            name("new_procedure")
        ),
        (ObjectKind::Procedure, Dialect::Mysql) => {
            format!("-- Run it with CALL {0}();\nCREATE PROCEDURE {0}()\nBEGIN\n  SELECT 1;\nEND;", name("new_procedure"))
        }
        (ObjectKind::Procedure, Dialect::SqlServer) => format!(
            "-- Run it with EXEC {0};\nCREATE PROCEDURE {0}\nAS\nBEGIN\n  SET NOCOUNT ON;\n  SELECT 1;\nEND",
            name("new_procedure")
        ),
        (ObjectKind::Procedure, Dialect::Oracle) => format!(
            "CREATE OR REPLACE PROCEDURE {}\nIS\nBEGIN\n  NULL;\nEND;",
            name("new_procedure")
        ),
        (ObjectKind::Procedure, Dialect::Snowflake) => format!(
            "-- Run it with CALL {0}();\nCREATE PROCEDURE {0}()\nRETURNS VARCHAR\nLANGUAGE SQL\nAS 'BEGIN RETURN ''Ran''; END';",
            name("new_procedure")
        ),
        (ObjectKind::Procedure, Dialect::BigQuery) => {
            format!("-- Run it with CALL {0}();\nCREATE PROCEDURE {0}()\nBEGIN\n  SELECT 1;\nEND;", name("new_procedure"))
        }
        (ObjectKind::Sequence, _) => sequence(name("new_sequence")),
        (ObjectKind::Type, _) => format!("CREATE TYPE {} AS ENUM ('draft', 'published');", name("new_type")),
        _ => return None,
    })
}

/// The statement that drops `object`.
pub fn drop_object(d: Dialect, object: &ObjectInfo) -> Result<String, SchemaError> {
    let name = d.qualified(&TableInfo { schema: object.schema.clone(), ..TableInfo::new(object.name.clone()) });
    let kind = match object.kind {
        ObjectKind::Function => "FUNCTION",
        ObjectKind::Procedure => "PROCEDURE",
        ObjectKind::Sequence => "SEQUENCE",
        ObjectKind::Type => "TYPE",
    };
    let routine = matches!(object.kind, ObjectKind::Function | ObjectKind::Procedure);
    Ok(match d {
        Dialect::Sqlite | Dialect::Redis | Dialect::Mongo => {
            return refuse(format!("this engine has no {}s", kind.to_lowercase()));
        }
        // Overloads share a name: the argument types tell them apart.
        Dialect::Postgres if routine => format!("DROP {kind} {name}{}", object.signature),
        // Its id is the name with the argument types: `"add"(NUMBER, NUMBER)`.
        Dialect::Snowflake if routine => match &object.schema {
            Some(schema) => format!("DROP {kind} {}.{}", d.quote_ident(schema), object.id),
            None => format!("DROP {kind} {}", object.id),
        },
        Dialect::Cassandra => format!("DROP FUNCTION {name}({})", object.id),
        // A table macro too.
        Dialect::DuckDb if routine => format!("DROP MACRO {name}"),
        _ => format!("DROP {kind} {name}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object(schema: Option<&str>, name: &str, kind: ObjectKind, signature: &str, id: &str) -> ObjectInfo {
        ObjectInfo {
            schema: schema.map(String::from),
            name: name.into(),
            kind,
            signature: signature.into(),
            id: id.into(),
        }
    }

    #[test]
    fn templates_are_one_statement_each_in_their_schema() {
        let kinds = [ObjectKind::Function, ObjectKind::Procedure, ObjectKind::Sequence, ObjectKind::Type];
        let dialects = [
            Dialect::Postgres,
            Dialect::Mysql,
            Dialect::SqlServer,
            Dialect::Oracle,
            Dialect::DuckDb,
            Dialect::Snowflake,
            Dialect::ClickHouse,
            Dialect::BigQuery,
            Dialect::Sqlite,
            Dialect::Cassandra,
        ];
        for d in dialects {
            for kind in kinds {
                let Some(sql) = new_object(d, kind, Some("sales")) else {
                    assert!(!makes_objects(d, kind), "{d:?} {kind:?} has no template");
                    continue;
                };
                assert!(makes_objects(d, kind));
                // A query tab runs it as it splits it.
                assert_eq!(tm_sql::split(&sql, d).len(), 1, "{d:?} {kind:?}:\n{sql}");
                assert!(sql.contains(&d.quote_ident("sales")), "{d:?} {kind:?}:\n{sql}");
            }
        }
        assert_eq!(
            new_object(Dialect::Postgres, ObjectKind::Sequence, None).unwrap(),
            "CREATE SEQUENCE \"new_sequence\"\n  START WITH 1\n  INCREMENT BY 1;"
        );
        assert!(new_object(Dialect::Sqlite, ObjectKind::Function, None).is_none());
        assert!(new_object(Dialect::Mysql, ObjectKind::Sequence, None).is_none());
    }

    #[test]
    fn objects_drop_as_each_engine_names_them() {
        let d = Dialect::Postgres;
        let add = object(Some("public"), "add", ObjectKind::Function, "(a integer, b integer)", "16390");
        assert_eq!(drop_object(d, &add).unwrap(), "DROP FUNCTION \"public\".\"add\"(a integer, b integer)");
        let tidy = object(Some("public"), "tidy", ObjectKind::Procedure, "()", "16391");
        assert_eq!(drop_object(d, &tidy).unwrap(), "DROP PROCEDURE \"public\".\"tidy\"()");
        let ids = object(Some("public"), "ids", ObjectKind::Sequence, "", "16392");
        assert_eq!(drop_object(d, &ids).unwrap(), "DROP SEQUENCE \"public\".\"ids\"");
        let mood = object(Some("public"), "mood", ObjectKind::Type, "", "16393");
        assert_eq!(drop_object(d, &mood).unwrap(), "DROP TYPE \"public\".\"mood\"");

        let mysql = object(None, "add", ObjectKind::Function, "(a int)", "FUNCTION");
        assert_eq!(drop_object(Dialect::Mysql, &mysql).unwrap(), "DROP FUNCTION `add`");
        let sqlserver = object(Some("dbo"), "tidy", ObjectKind::Procedure, "()", "581577110");
        assert_eq!(drop_object(Dialect::SqlServer, &sqlserver).unwrap(), "DROP PROCEDURE [dbo].[tidy]");
        let duck = object(Some("crm"), "rows_of", ObjectKind::Function, "(n)", "crm.rows_of");
        assert_eq!(drop_object(Dialect::DuckDb, &duck).unwrap(), "DROP MACRO \"crm\".\"rows_of\"");
        let snow = object(None, "add", ObjectKind::Function, "(A NUMBER)", "\"add\"(NUMBER)");
        assert_eq!(drop_object(Dialect::Snowflake, &snow).unwrap(), "DROP FUNCTION \"add\"(NUMBER)");
        let cql = object(None, "add", ObjectKind::Function, "(a int)", "int");
        assert_eq!(drop_object(Dialect::Cassandra, &cql).unwrap(), "DROP FUNCTION \"add\"(int)");
        assert!(drop_object(Dialect::Sqlite, &mysql).is_err());
    }
}
