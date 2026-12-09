//! Users and their privileges, as TablePlus's User Management edits them:
//! MySQL's and MariaDB's accounts (`'name'@'host'`) with privileges on the
//! server and on each database; PostgreSQL's roles with their attributes
//! and privileges on databases, schemas and the tables in each schema.

use std::collections::{BTreeMap, BTreeSet};

use tm_core::{Database, Dialect, QueryResult, Value};

use crate::{SchemaError, refuse};

pub fn manages_users(d: Dialect) -> bool {
    matches!(d, Dialect::Postgres | Dialect::Mysql)
}

/// A MySQL account, or a PostgreSQL role (whose host is empty).
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Account {
    pub name: String,
    pub host: String,
}

impl Account {
    pub fn label(&self) -> String {
        match self.host.is_empty() {
            true => self.name.clone(),
            false => format!("{}@{}", self.name, self.host),
        }
    }

    fn sql(&self, d: Dialect) -> String {
        match d {
            Dialect::Mysql => format!("{}@{}", d.quote_str(&self.name), d.quote_str(&self.host)),
            _ => d.quote_ident(&self.name),
        }
    }
}

/// What privileges apply to.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Scope {
    /// MySQL's server-wide privileges; PostgreSQL's role attributes.
    Global,
    Database(String),
    Schema(String),
    /// Every table and view in a PostgreSQL schema.
    Tables(String),
}

impl Scope {
    pub fn label(&self, d: Dialect) -> String {
        match (self, d) {
            (Scope::Global, Dialect::Postgres) => "Role attributes".into(),
            (Scope::Global, _) => "Global (every database)".into(),
            (Scope::Database(name), _) => format!("Database {name}"),
            (Scope::Schema(name), _) => format!("Schema {name}"),
            (Scope::Tables(name), _) => format!("Tables in {name}"),
        }
    }
}

/// The privileges held in each scope.
pub type Privileges = BTreeMap<Scope, BTreeSet<String>>;

const MYSQL_GLOBAL: &[&str] = &[
    "SELECT", "INSERT", "UPDATE", "DELETE", "CREATE", "DROP", "ALTER", "INDEX", "REFERENCES",
    "CREATE TEMPORARY TABLES", "LOCK TABLES", "EXECUTE", "CREATE VIEW", "SHOW VIEW", "CREATE ROUTINE",
    "ALTER ROUTINE", "EVENT", "TRIGGER", "CREATE USER", "PROCESS", "RELOAD", "SHUTDOWN", "FILE",
    "SHOW DATABASES", "REPLICATION SLAVE", "REPLICATION CLIENT",
];
const MYSQL_DATABASE: &[&str] = &[
    "SELECT", "INSERT", "UPDATE", "DELETE", "CREATE", "DROP", "ALTER", "INDEX", "REFERENCES",
    "CREATE TEMPORARY TABLES", "LOCK TABLES", "EXECUTE", "CREATE VIEW", "SHOW VIEW", "CREATE ROUTINE",
    "ALTER ROUTINE", "EVENT", "TRIGGER",
];
/// With the `pg_roles` column each is read from.
const PG_ATTRIBUTES: &[(&str, &str)] = &[
    ("LOGIN", "rolcanlogin"),
    ("SUPERUSER", "rolsuper"),
    ("CREATEDB", "rolcreatedb"),
    ("CREATEROLE", "rolcreaterole"),
    ("INHERIT", "rolinherit"),
    ("REPLICATION", "rolreplication"),
    ("BYPASSRLS", "rolbypassrls"),
];
const PG_DATABASE: &[&str] = &["CONNECT", "CREATE", "TEMPORARY"];
const PG_SCHEMA: &[&str] = &["USAGE", "CREATE"];
const PG_TABLES: &[&str] = &["SELECT", "INSERT", "UPDATE", "DELETE", "TRUNCATE", "REFERENCES", "TRIGGER"];

/// The privileges a scope offers, in the order to show them.
pub fn privileges_of(d: Dialect, scope: &Scope) -> Vec<&'static str> {
    match (d, scope) {
        (Dialect::Mysql, Scope::Global) => MYSQL_GLOBAL.to_vec(),
        (Dialect::Mysql, _) => MYSQL_DATABASE.to_vec(),
        (_, Scope::Global) => PG_ATTRIBUTES.iter().map(|(name, _)| *name).collect(),
        (_, Scope::Database(_)) => PG_DATABASE.to_vec(),
        (_, Scope::Schema(_)) => PG_SCHEMA.to_vec(),
        (_, Scope::Tables(_)) => PG_TABLES.to_vec(),
    }
}

/// What [`create_account`] makes an account hold: a PostgreSQL role
/// inherits (and doesn't log in until it's given `LOGIN`).
pub fn new_account(d: Dialect) -> Privileges {
    let mut privileges = Privileges::new();
    if d == Dialect::Postgres {
        privileges.insert(Scope::Global, BTreeSet::from(["INHERIT".to_string()]));
    }
    privileges
}

type Result<T> = std::result::Result<T, SchemaError>;

/// `sql`'s rows, its error in this crate's terms.
fn run(db: &dyn Database, sql: &str) -> Result<QueryResult> {
    db.execute(sql).map_err(|err| SchemaError(tm_core::error_text(&err)))
}

fn text(value: &Value) -> String {
    match value {
        Value::Text(text) => text.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn is_true(value: &Value) -> bool {
    match value {
        Value::Bool(b) => *b,
        Value::Int(n) => *n != 0,
        Value::Text(t) => matches!(t.as_str(), "t" | "true" | "1"),
        _ => false,
    }
}

/// Every account, by name.
pub fn list_accounts(db: &dyn Database) -> Result<Vec<Account>> {
    let d = db.dialect();
    let sql = match d {
        Dialect::Mysql => "SELECT User, Host FROM mysql.user ORDER BY User, Host",
        Dialect::Postgres => "SELECT rolname, '' FROM pg_roles WHERE rolname !~ '^pg_' ORDER BY 1",
        _ => return refuse("this engine has no users to manage here"),
    };
    Ok(run(db, sql)?
        .rows
        .iter()
        .map(|row| Account { name: text(&row[0]), host: text(&row[1]) })
        .collect())
}

/// The scopes to show: the server, then each database (MySQL); or the
/// role, each database, then each schema of this one and its tables.
pub fn scopes(db: &dyn Database) -> Result<Vec<Scope>> {
    let mut scopes = vec![Scope::Global];
    match db.dialect() {
        Dialect::Mysql => {
            for row in run(db, "SHOW DATABASES")?.rows {
                let name = text(&row[0]);
                if !["information_schema", "performance_schema", "mysql", "sys"].contains(&name.as_str()) {
                    scopes.push(Scope::Database(name));
                }
            }
        }
        _ => {
            let databases = run(db, "SELECT datname FROM pg_database WHERE NOT datistemplate ORDER BY 1")?;
            scopes.extend(databases.rows.iter().map(|row| Scope::Database(text(&row[0]))));
            let schemas = run(
                db,
                "SELECT nspname FROM pg_namespace WHERE nspname !~ '^pg_' AND nspname <> 'information_schema' ORDER BY 1",
            )?;
            for row in schemas.rows {
                let name = text(&row[0]);
                scopes.push(Scope::Schema(name.clone()));
                scopes.push(Scope::Tables(name));
            }
        }
    }
    Ok(scopes)
}

/// What `account` holds, in the scopes [`scopes`] lists. A PostgreSQL
/// table privilege counts for a schema when every table in it has it.
pub fn read_privileges(db: &dyn Database, account: &Account) -> Result<Privileges> {
    let d = db.dialect();
    let mut held = Privileges::new();
    let mut add = |scope: Scope, privilege: String| {
        held.entry(scope).or_default().insert(privilege);
    };
    match d {
        Dialect::Mysql => {
            let grantee = d.quote_str(&format!("'{}'@'{}'", account.name, account.host));
            let sql = format!("SELECT PRIVILEGE_TYPE FROM information_schema.USER_PRIVILEGES WHERE GRANTEE = {grantee}");
            for row in run(db, &sql)?.rows {
                add(Scope::Global, text(&row[0]));
            }
            let sql = format!(
                "SELECT TABLE_SCHEMA, PRIVILEGE_TYPE FROM information_schema.SCHEMA_PRIVILEGES WHERE GRANTEE = {grantee}"
            );
            for row in run(db, &sql)?.rows {
                add(Scope::Database(text(&row[0])), text(&row[1]));
            }
        }
        _ => {
            let role = d.quote_str(&account.name);
            let columns: Vec<&str> = PG_ATTRIBUTES.iter().map(|(_, column)| *column).collect();
            let sql = format!("SELECT {} FROM pg_roles WHERE rolname = {role}", columns.join(", "));
            if let Some(row) = run(db, &sql)?.rows.first() {
                for ((name, _), value) in PG_ATTRIBUTES.iter().zip(row) {
                    if is_true(value) {
                        add(Scope::Global, name.to_string());
                    }
                }
            }
            let oid = format!("(SELECT oid FROM pg_roles WHERE rolname = {role})");
            let sql = format!(
                "SELECT d.datname, a.privilege_type FROM pg_database d, \
                 aclexplode(COALESCE(d.datacl, acldefault('d', d.datdba))) a WHERE a.grantee = {oid}"
            );
            for row in run(db, &sql)?.rows {
                add(Scope::Database(text(&row[0])), text(&row[1]));
            }
            let sql = format!(
                "SELECT n.nspname, a.privilege_type FROM pg_namespace n, \
                 aclexplode(COALESCE(n.nspacl, acldefault('n', n.nspowner))) a WHERE a.grantee = {oid}"
            );
            for row in run(db, &sql)?.rows {
                add(Scope::Schema(text(&row[0])), text(&row[1]));
            }
            // What `ON ALL TABLES IN SCHEMA` reaches: tables, views,
            // materialized views, foreign and partitioned tables.
            let sql = format!(
                "WITH t AS (SELECT c.relnamespace, c.relacl, c.relowner FROM pg_class c \
                 WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f')) \
                 SELECT n.nspname, a.privilege_type FROM t JOIN pg_namespace n ON n.oid = t.relnamespace, \
                 aclexplode(COALESCE(t.relacl, acldefault('r', t.relowner))) a WHERE a.grantee = {oid} \
                 GROUP BY n.oid, n.nspname, a.privilege_type \
                 HAVING count(*) = (SELECT count(*) FROM t t2 WHERE t2.relnamespace = n.oid)"
            );
            for row in run(db, &sql)?.rows {
                add(Scope::Tables(text(&row[0])), text(&row[1]));
            }
        }
    }
    Ok(held)
}

fn check_name(account: &Account) -> Result<()> {
    if account.name.trim().is_empty() { refuse("the user needs a name") } else { Ok(()) }
}

/// Make `account`, with `password` when there is one.
pub fn create_account(d: Dialect, account: &Account, password: &str) -> Result<String> {
    check_name(account)?;
    let target = account.sql(d);
    let given = !password.is_empty();
    let password = d.quote_str(password);
    Ok(match (d, given) {
        (Dialect::Mysql, true) => format!("CREATE USER {target} IDENTIFIED BY {password}"),
        (Dialect::Mysql, false) => format!("CREATE USER {target}"),
        (_, true) => format!("CREATE ROLE {target} WITH PASSWORD {password}"),
        (_, false) => format!("CREATE ROLE {target}"),
    })
}

pub fn set_password(d: Dialect, account: &Account, password: &str) -> String {
    let password = d.quote_str(password);
    match d {
        Dialect::Mysql => format!("ALTER USER {} IDENTIFIED BY {password}", account.sql(d)),
        _ => format!("ALTER ROLE {} WITH PASSWORD {password}", account.sql(d)),
    }
}

/// `from` renamed (and on MySQL, moved to another host). A PostgreSQL
/// role's MD5 password is cleared by a rename: set one with it.
pub fn rename_account(d: Dialect, from: &Account, to: &Account) -> Result<String> {
    check_name(to)?;
    Ok(match d {
        Dialect::Mysql => format!("RENAME USER {} TO {}", from.sql(d), to.sql(d)),
        _ => format!("ALTER ROLE {} RENAME TO {}", from.sql(d), to.sql(d)),
    })
}

pub fn drop_account(d: Dialect, account: &Account) -> String {
    match d {
        Dialect::Mysql => format!("DROP USER {}", account.sql(d)),
        _ => format!("DROP ROLE {}", account.sql(d)),
    }
}

/// The statements taking `account` from `before` to `after` in one scope.
pub fn grant_changes(
    d: Dialect,
    account: &Account,
    scope: &Scope,
    before: &BTreeSet<String>,
    after: &BTreeSet<String>,
) -> Vec<String> {
    let offered = privileges_of(d, scope);
    let ordered = |set: &BTreeSet<String>, other: &BTreeSet<String>| -> Vec<&str> {
        offered.iter().copied().filter(|p| set.contains(*p) && !other.contains(*p)).collect()
    };
    let (granted, revoked) = (ordered(after, before), ordered(before, after));
    if granted.is_empty() && revoked.is_empty() {
        return Vec::new();
    }
    let target = account.sql(d);
    if d == Dialect::Postgres && *scope == Scope::Global {
        let mut options: Vec<String> = granted.iter().map(|p| p.to_string()).collect();
        options.extend(revoked.iter().map(|p| format!("NO{p}")));
        return vec![format!("ALTER ROLE {target} WITH {}", options.join(" "))];
    }
    let on = match (d, scope) {
        (Dialect::Mysql, Scope::Global) => "*.*".to_string(),
        (Dialect::Mysql, Scope::Database(name)) => format!("{}.*", d.quote_ident(name)),
        (_, Scope::Database(name)) => format!("DATABASE {}", d.quote_ident(name)),
        (_, Scope::Schema(name)) => format!("SCHEMA {}", d.quote_ident(name)),
        (_, Scope::Tables(name)) => format!("ALL TABLES IN SCHEMA {}", d.quote_ident(name)),
        _ => return Vec::new(),
    };
    let mut statements = Vec::new();
    if !granted.is_empty() {
        statements.push(format!("GRANT {} ON {on} TO {target}", granted.join(", ")));
    }
    if !revoked.is_empty() {
        statements.push(format!("REVOKE {} ON {on} FROM {target}", revoked.join(", ")));
    }
    statements
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn accounts_are_made_and_granted_per_engine() {
        let alice = Account { name: "alice".into(), host: "%".into() };
        assert_eq!(create_account(Dialect::Mysql, &alice, "pw").unwrap(), "CREATE USER 'alice'@'%' IDENTIFIED BY 'pw'");
        assert_eq!(
            grant_changes(Dialect::Mysql, &alice, &Scope::Database("shop".into()), &set(&["DROP"]), &set(&["SELECT", "INSERT"])),
            vec![
                "GRANT SELECT, INSERT ON `shop`.* TO 'alice'@'%'".to_string(),
                "REVOKE DROP ON `shop`.* FROM 'alice'@'%'".to_string()
            ]
        );
        let bob = Account { name: "bob".into(), host: String::new() };
        assert_eq!(create_account(Dialect::Postgres, &bob, "").unwrap(), "CREATE ROLE \"bob\"");
        assert_eq!(
            grant_changes(Dialect::Postgres, &bob, &Scope::Global, &set(&["INHERIT"]), &set(&["LOGIN"])),
            vec!["ALTER ROLE \"bob\" WITH LOGIN NOINHERIT".to_string()]
        );
        assert_eq!(
            grant_changes(Dialect::Postgres, &bob, &Scope::Tables("public".into()), &set(&[]), &set(&["SELECT"])),
            vec!["GRANT SELECT ON ALL TABLES IN SCHEMA \"public\" TO \"bob\"".to_string()]
        );
        assert!(grant_changes(Dialect::Postgres, &bob, &Scope::Schema("s".into()), &set(&["USAGE"]), &set(&["USAGE"])).is_empty());
    }

    /// Against the servers in `TM_TEST_POSTGRES` and `TM_TEST_MYSQL`: a
    /// user is made, granted to, read back, revoked from and dropped.
    #[test]
    fn privileges_round_trip_on_live_servers() {
        use tm_core::ConnectionConfig;
        for var in ["TM_TEST_POSTGRES", "TM_TEST_MYSQL"] {
            let Ok(url) = std::env::var(var) else {
                continue;
            };
            let db = tm_connect::connect(&ConnectionConfig::from_url(&url).unwrap()).unwrap();
            let d = db.dialect();
            let account = Account { name: "tm_probe".into(), host: if d == Dialect::Mysql { "%".into() } else { String::new() } };
            let _ = db.execute(&drop_account(d, &account));
            db.execute(&create_account(d, &account, "s3cret'").unwrap()).unwrap();
            let all = scopes(db.as_ref()).unwrap();
            let scope = all.iter().find(|s| matches!(s, Scope::Tables(_) | Scope::Database(_))).unwrap().clone();
            let wanted = set(&privileges_of(d, &scope)[..1]);
            for statement in grant_changes(d, &account, &scope, &BTreeSet::new(), &wanted) {
                db.execute(&statement).unwrap();
            }
            let held = read_privileges(db.as_ref(), &account).unwrap();
            assert_eq!(held.get(&scope), Some(&wanted), "{var}: {held:?}");
            for statement in grant_changes(d, &account, &scope, &wanted, &BTreeSet::new()) {
                db.execute(&statement).unwrap();
            }
            assert_eq!(read_privileges(db.as_ref(), &account).unwrap().get(&scope), None, "{var}");
            db.execute(&drop_account(d, &account)).unwrap();
        }
    }
}
