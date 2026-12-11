//! A migration between real servers. Run with throwaway MySQL 8 and
//! PostgreSQL servers (root without a password; postgres/postgres):
//!
//! ```sh
//! TM_LIVE_MYSQL_PORT=33061 TM_LIVE_PG_PORT=54321 cargo test -p tm-migrate --test live -- --ignored
//! ```
//!
//! MariaDB 10.6+ works in MySQL's place.

use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};

use tm_core::{ConnectionConfig, Database, Driver, Value};
use tm_migrate::{
    Checkpoint, Options, Outcome, Run, Scans, Status,
    run::{Key, run},
};

fn port(name: &str) -> u16 {
    std::env::var(name).unwrap_or_else(|_| panic!("set {name}")).parse().unwrap()
}

fn mysql(database: &str) -> std::sync::Arc<dyn Database> {
    let mut config = ConnectionConfig::new(Driver::Mysql);
    config.host = "127.0.0.1".into();
    config.port = port("TM_LIVE_MYSQL_PORT");
    config.user = "root".into();
    config.database = database.into();
    tm_connect::session(&config).unwrap()
}

/// A session on `database` that asks for compression, as a migration's do.
fn compressed(database: &str) -> std::sync::Arc<dyn Database> {
    let mut config = ConnectionConfig::new(Driver::Mysql);
    config.host = "127.0.0.1".into();
    config.port = port("TM_LIVE_MYSQL_PORT");
    config.user = "root".into();
    config.database = database.into();
    config.options.insert("compress".into(), "true".into());
    tm_connect::session(&config).unwrap()
}

fn postgres() -> std::sync::Arc<dyn Database> {
    let mut config = ConnectionConfig::new(Driver::Postgres);
    config.host = "127.0.0.1".into();
    config.port = port("TM_LIVE_PG_PORT");
    config.user = "postgres".into();
    config.password = "postgres".into();
    config.database = "postgres".into();
    tm_connect::session(&config).unwrap()
}

/// Sessions writing with the first, `options.writers` in all.
fn writers(options: &Options) -> Vec<std::sync::Arc<dyn Database>> {
    (1..options.writers).map(|_| postgres()).collect()
}

fn one(db: &dyn Database, sql: &str) -> Value {
    db.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e:#}")).rows.remove(0).remove(0)
}

const FIXTURE: &str = r#"
SET SESSION sql_mode = '';
CREATE TABLE users (
  id CHAR(36) PRIMARY KEY,
  email VARCHAR(255) NOT NULL,
  active TINYINT(1) NOT NULL DEFAULT 1,
  role ENUM('admin','user') NOT NULL DEFAULT 'user',
  bio TEXT,
  created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
  updated_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP,
  UNIQUE KEY email (email(20))
) COMMENT='people who buy';
CREATE TABLE orders (
  id BIGINT UNSIGNED AUTO_INCREMENT PRIMARY KEY,
  user_id CHAR(36) NOT NULL,
  total DECIMAL(10,2) NOT NULL DEFAULT 0.00,
  shipped DATETIME NULL,
  note VARCHAR(100) COMMENT 'free text',
  flags SET('gift','rush'),
  data JSON,
  raw VARBINARY(8),
  at_time TIME,
  yr YEAR,
  ratio DOUBLE,
  KEY user_id (user_id),
  CONSTRAINT orders_user FOREIGN KEY (user_id) REFERENCES users (id) ON DELETE CASCADE
) AUTO_INCREMENT = 10;
CREATE TABLE items (
  order_id BIGINT UNSIGNED NOT NULL,
  sku VARCHAR(20) NOT NULL,
  qty INT NOT NULL,
  PRIMARY KEY (order_id, sku),
  CONSTRAINT items_order FOREIGN KEY (order_id) REFERENCES orders (id)
);
CREATE TABLE log (line TEXT, at DATETIME);
CREATE VIEW totals AS SELECT user_id, SUM(total) AS t FROM orders GROUP BY user_id;
INSERT INTO users (id, email, active, role, bio) VALUES
  ('2f1c7a52-6e1b-4c1e-9c39-0d9b0f6f1a01', 'ada@example.com', 1, 'admin', 'tab\there\nnew line, back\\slash, it''s ✓ 🦀'),
  ('2f1c7a52-6e1b-4c1e-9c39-0d9b0f6f1a02', 'bob@example.com', 0, 'user', CONCAT('nul', CHAR(0), 'byte')),
  ('2f1c7a52-6e1b-4c1e-9c39-0d9b0f6f1a03', 'cy@example.com', 1, '', NULL);
INSERT INTO orders (user_id, total, shipped, note, flags, data, raw, at_time, yr, ratio)
WITH RECURSIVE n (i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 2500)
SELECT CONCAT('2f1c7a52-6e1b-4c1e-9c39-0d9b0f6f1a0', 1 + i % 3), i / 4,
  CASE i WHEN 7 THEN '0000-00-00 00:00:00' WHEN 8 THEN '2024-03-00 10:00:00' ELSE '2024-02-29 13:14:15' END,
  IF(i = 1, 'quote '' tab \t backslash \\ end', CONCAT('order — ', i)), IF(i % 2 = 0, 'gift,rush', NULL),
  JSON_OBJECT('n', i, 'tags', JSON_ARRAY('a', 'b')), UNHEX('00FF10'), '12:30:00', 2024, i / 3
FROM n;
INSERT INTO items (order_id, sku, qty)
WITH RECURSIVE n (i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 900)
SELECT 10 + i % 300, CONCAT(CHAR(65 + i % 3), '-', i), i FROM n;
INSERT INTO log (line, at)
WITH RECURSIVE n (i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 1234)
SELECT CONCAT('line ', i), NOW() FROM n;
"#;

/// Views, routines and triggers, made after the rows: the last can't be
/// translated (it returns rows to the caller).
const OBJECTS: &[&str] = &[
    "CREATE VIEW user_orders AS SELECT u.email, COUNT(o.id) AS n, IFNULL(SUM(o.total), 0) AS spent, \
     GROUP_CONCAT(DISTINCT o.yr ORDER BY o.yr SEPARATOR '|') AS years, DATE_FORMAT(MAX(o.shipped), '%Y-%m') AS last_month \
     FROM users u LEFT JOIN orders o ON o.user_id = u.id GROUP BY u.email",
    "CREATE VIEW big_spenders AS SELECT email FROM user_orders WHERE spent > 100",
    "CREATE FUNCTION orders_over(p_min DECIMAL(10,2)) RETURNS INT READS SQL DATA
     BEGIN
       DECLARE n INT DEFAULT 0;
       SELECT COUNT(*) INTO n FROM orders WHERE total >= p_min;
       IF n > 100000 THEN
         SET n = n - 1;
       ELSEIF n = 0 THEN
         SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = 'no orders';
       END IF;
       RETURN n;
     END",
    "CREATE PROCEDURE bump_qty(IN p_sku VARCHAR(20), IN p_by INT)
     BEGIN
       DECLARE i INT DEFAULT 0;
       WHILE i < p_by DO
         UPDATE items SET qty = qty + 1 WHERE sku = p_sku;
         SET i = i + 1;
       END WHILE;
     END",
    "CREATE TRIGGER items_upper BEFORE INSERT ON items FOR EACH ROW
     BEGIN
       IF NEW.qty < 0 THEN
         SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = 'negative quantity';
       END IF;
       SET NEW.sku = UPPER(NEW.sku);
     END",
    "CREATE PROCEDURE noisy() BEGIN SELECT * FROM log; END",
];

#[test]
#[ignore = "needs MySQL and PostgreSQL servers"]
fn migrates_and_resumes() {
    let admin = mysql("");
    admin.execute("DROP DATABASE IF EXISTS tm_live").unwrap();
    admin.execute("CREATE DATABASE tm_live CHARACTER SET utf8mb4").unwrap();
    let source = mysql("tm_live");
    let mariadb = matches!(one(source.as_ref(), "SELECT VERSION()"), Value::Text(v) if v.to_lowercase().contains("mariadb"));
    source
        .execute(if mariadb { "SET SESSION max_recursive_iterations = 10000" } else { "SET SESSION cte_max_recursion_depth = 10000" })
        .unwrap();
    source.execute(FIXTURE).unwrap();
    for sql in OBJECTS {
        source.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e:#}"));
    }
    let target = postgres();
    target.execute("DROP SCHEMA IF EXISTS shop CASCADE").unwrap();

    let options = Options { schema: "shop".into(), batch_size: 100, ..Default::default() };
    let never = AtomicBool::new(false);
    // The plan, and the tables whose data it read.
    let prepare = |source: &dyn Database,
                   target: &dyn Database,
                   options: &Options,
                   resume: Option<&Checkpoint>,
                   scans: &mut Scans| {
        let mut read = Vec::new();
        let mut heard = |table: &str, _, _| {
            if !table.is_empty() {
                read.push(table.to_string());
            }
        };
        let plan = tm_migrate::prepare(source, target, options, resume, scans, &never, &mut heard).unwrap();
        (plan, read)
    };
    let mut scans = Scans::new();
    let (_, read) = prepare(source.as_ref(), target.as_ref(), &options, None, &mut scans);
    assert_eq!(read, ["items", "log", "orders", "users"]);
    // A cast changes the plan, not the data: only the tables where the
    // scan found something are read again, as a fix in MySQL changes them.
    let cast = Options { casts: "orders.at_time=interval".into(), ..options.clone() };
    let (_, read) = prepare(source.as_ref(), target.as_ref(), &cast, None, &mut scans);
    assert_eq!(read, ["orders", "users"]);
    let (plan, _) = prepare(source.as_ref(), target.as_ref(), &options, None, &mut scans);
    let blockers: Vec<_> = plan.blockers().collect();
    assert!(blockers.is_empty(), "{blockers:#?}");
    let warnings: Vec<&str> = plan.warnings().map(|w| w.text.as_str()).collect();
    assert!(warnings.iter().any(|w| w.contains("orders.shipped: 2 rows") && w.contains("zero date")), "{warnings:#?}");
    assert!(warnings.iter().any(|w| w.contains("users.bio") && w.contains("NUL")), "{warnings:#?}");
    assert!(!warnings.iter().any(|w| w.contains("orders.note")), "an em dash isn't a NUL byte: {warnings:#?}");
    assert!(warnings.iter().any(|w| w.contains("users.role") && w.contains("empty marker")), "{warnings:#?}");
    assert!(warnings.iter().any(|w| w.contains("6 views, functions and triggers in all are translated")), "{warnings:#?}");
    assert!(warnings.iter().any(|w| w.contains("1 view, function or trigger can't be translated")), "{warnings:#?}");

    // Stop part way through orders, then resume.
    let (stop, status) = (AtomicBool::new(false), Mutex::new(Status::default()));
    let extra = writers(&options);
    let job = Run {
        source: source.as_ref(),
        readers: Vec::new(),
        target: target.as_ref(),
        writers: extra.iter().map(|w| w.as_ref()).collect(),
        plan: &plan,
        stop: &stop,
        status: &status,
    };
    let mut checkpoint = Checkpoint::default();
    let outcome = run(&job, &mut checkpoint, &mut |c| {
        if c.tables.get("orders").is_some_and(|t| t.copied >= 700) {
            stop.store(true, Ordering::SeqCst);
        }
    })
    .unwrap();
    assert_eq!(outcome, Outcome::Stopped);
    let saved = serde_json::to_string(&checkpoint).unwrap();
    let mut checkpoint: Checkpoint = serde_json::from_str(&saved).unwrap();
    assert!(checkpoint.tables["orders"].copied >= 700 && !checkpoint.tables["orders"].done);
    // As though the last three batches had landed before one ahead of them:
    // the resumed run writes them again without doubling a row.
    let orders = checkpoint.tables.get_mut("orders").unwrap();
    let Some([Key::Int(last)]) = orders.after.as_deref() else { panic!("{:?}", orders.after) };
    let last = *last;
    assert_eq!(orders.sent, orders.after, "a stop waits for the batches being written");
    orders.after = Some(vec![Key::Int(last - 300)]);
    orders.copied -= 300;

    let source = mysql("tm_live");
    let target = postgres();
    // After a restart nothing is remembered but the checkpoint: the tables
    // copied keep their saved scans, the rest are read again.
    assert!(checkpoint.tables["items"].done && checkpoint.tables["log"].done);
    let (plan, read) =
        prepare(source.as_ref(), target.as_ref(), &checkpoint.options, Some(&checkpoint), &mut Scans::new());
    assert_eq!(read, ["orders", "users"]);
    let stop = AtomicBool::new(false);
    let extra = writers(&checkpoint.options);
    let job = Run {
        source: source.as_ref(),
        readers: Vec::new(),
        target: target.as_ref(),
        writers: extra.iter().map(|w| w.as_ref()).collect(),
        plan: &plan,
        stop: &stop,
        status: &status,
    };
    assert_eq!(run(&job, &mut checkpoint, &mut |_| {}).unwrap(), Outcome::Finished);
    let status = status.lock().unwrap();
    assert!(!status.log.iter().any(|l| l.error), "{:#?}", status.log);

    let pg = target.as_ref();
    for (table, rows) in [("users", 3), ("orders", 2500), ("items", 900), ("log", 1234)] {
        assert_eq!(one(pg, &format!("SELECT count(*) FROM shop.{table}")), Value::Int(rows), "{table}");
    }
    let column_type = |table: &str, column: &str| {
        one(pg, &format!("SELECT format_type(atttypid, atttypmod) FROM pg_attribute WHERE attrelid = 'shop.{table}'::regclass AND attname = '{column}'"))
    };
    assert_eq!(column_type("users", "id"), Value::from("uuid"));
    assert_eq!(column_type("orders", "user_id"), Value::from("uuid"));
    assert_eq!(column_type("orders", "id"), Value::from("bigint"));
    assert_eq!(column_type("users", "active"), Value::from("boolean"));
    assert_eq!(column_type("orders", "data"), Value::from("jsonb"), "MariaDB's JSON is LONGTEXT and a check");
    assert_eq!(
        one(pg, "SELECT bio FROM shop.users WHERE email = 'ada@example.com'"),
        Value::from("tab\there\nnew line, back\\slash, it's ✓ 🦀")
    );
    assert_eq!(one(pg, "SELECT bio FROM shop.users WHERE email = 'bob@example.com'"), Value::from("nulbyte"));
    assert_eq!(one(pg, "SELECT role::text FROM shop.users WHERE email = 'cy@example.com'"), Value::from(""));
    assert_eq!(one(pg, "SELECT note FROM shop.orders WHERE id = 10"), Value::from("quote ' tab \t backslash \\ end"));
    assert_eq!(one(pg, "SELECT shipped IS NULL FROM shop.orders WHERE id = 16"), Value::Bool(true));
    assert_eq!(one(pg, "SELECT shipped IS NULL FROM shop.orders WHERE id = 17"), Value::Bool(true), "2024-03-00");
    assert_eq!(one(pg, "SELECT encode(raw, 'hex') FROM shop.orders WHERE id = 10"), Value::from("00ff10"));
    assert_eq!(one(pg, "SELECT data->>'n' FROM shop.orders WHERE id = 11"), Value::from("2"));
    assert_eq!(one(pg, "SELECT flags FROM shop.orders WHERE id = 11"), Value::from("gift,rush"));
    // Each table was analyzed as it was copied: PostgreSQL knows its size
    // and its columns without waiting for autovacuum.
    assert_eq!(one(pg, "SELECT reltuples::int FROM pg_class WHERE oid = 'shop.log'::regclass"), Value::Int(1234));
    assert_eq!(one(pg, "SELECT count(*) FROM pg_stats WHERE schemaname = 'shop' AND tablename = 'orders'"), Value::Int(11));
    // Keys, indexes, comments and the identity.
    assert_eq!(one(pg, "SELECT count(*) FROM pg_constraint WHERE connamespace = 'shop'::regnamespace AND contype = 'f'"), Value::Int(2));
    assert_eq!(one(pg, "SELECT count(*) FROM pg_indexes WHERE schemaname = 'shop' AND indexname = 'users_email'"), Value::Int(1));
    assert_eq!(one(pg, "SELECT obj_description('shop.users'::regclass)"), Value::from("people who buy"));
    // The identity goes on where MySQL's AUTO_INCREMENT would (which
    // allocates in blocks for INSERT … SELECT, past the last id).
    let _ = source.execute("SET SESSION information_schema_stats_expiry = 0");
    let next = one(source.as_ref(), "SELECT AUTO_INCREMENT FROM information_schema.TABLES WHERE TABLE_SCHEMA = 'tm_live' AND TABLE_NAME = 'orders'");
    assert!(matches!(next, Value::Int(n) if n >= 2510), "{next:?}");
    assert_eq!(one(pg, "INSERT INTO shop.orders (user_id) VALUES ('2f1c7a52-6e1b-4c1e-9c39-0d9b0f6f1a01') RETURNING id"), next);
    let manual = tm_migrate::run::manual_sql(&plan, &status);
    assert!(manual.contains("CREATE TRIGGER"), "{manual}");
    assert!(manual.contains("The procedure noisy needs finishing by hand: a SELECT that returns rows"), "{manual}");
    // The views (one on the other), the function, the procedure and the
    // trigger work in PostgreSQL.
    assert_eq!(one(pg, "SELECT count(*) FROM shop.user_orders"), Value::Int(3));
    assert_eq!(one(pg, "SELECT years FROM shop.user_orders WHERE email = 'ada@example.com'"), Value::from("2024"));
    assert_eq!(one(pg, "SELECT last_month FROM shop.user_orders WHERE email = 'ada@example.com'"), Value::from("2024-02"));
    assert!(matches!(one(pg, "SELECT count(*) FROM shop.big_spenders"), Value::Int(n) if n > 0));
    assert_eq!(one(pg, "SELECT shop.orders_over(600)"), one(pg, "SELECT count(*)::int FROM shop.orders WHERE total >= 600"));
    let refused = pg.execute("SELECT shop.orders_over(1000000)").unwrap_err();
    assert!(format!("{refused:#}").contains("no orders"), "{refused:#}");
    let Value::Int(qty) = one(pg, "SELECT qty FROM shop.items WHERE sku = 'A-3'") else { panic!("qty") };
    pg.execute("CALL shop.bump_qty('A-3', 2)").unwrap();
    assert_eq!(one(pg, "SELECT qty FROM shop.items WHERE sku = 'A-3'"), Value::Int(qty + 2));
    pg.execute("INSERT INTO shop.items VALUES (10, 'x-new', 1)").unwrap();
    assert_eq!(one(pg, "SELECT count(*) FROM shop.items WHERE sku = 'X-NEW'"), Value::Int(1));
    let refused = pg.execute("INSERT INTO shop.items VALUES (10, 'y', -1)").unwrap_err();
    assert!(format!("{refused:#}").contains("negative quantity"), "{refused:#}");
    // The trigger written for ON UPDATE CURRENT_TIMESTAMP runs, and works.
    let trigger = plan.manual.iter().find(|m| m.sql.contains("CREATE TRIGGER")).unwrap();
    pg.execute(&trigger.sql).unwrap_or_else(|e| panic!("{}: {e:#}", trigger.sql));
    pg.execute("UPDATE shop.users SET updated_at = '2000-01-01', created_at = '2000-01-01'").unwrap();
    pg.execute("UPDATE shop.users SET email = 'ada@example.org' WHERE email = 'ada@example.com'").unwrap();
    assert_eq!(one(pg, "SELECT updated_at > created_at FROM shop.users WHERE email = 'ada@example.org'"), Value::Bool(true));
    assert_eq!(one(pg, "SELECT updated_at = created_at FROM shop.users WHERE email = 'bob@example.com'"), Value::Bool(true));

    admin.execute("DROP DATABASE tm_live").unwrap();
    pg.execute("DROP SCHEMA shop CASCADE").unwrap();
}

#[test]
#[ignore = "needs MySQL and PostgreSQL servers"]
fn copies_a_large_table() {
    let admin = mysql("");
    admin.execute("DROP DATABASE IF EXISTS tm_large").unwrap();
    admin.execute("CREATE DATABASE tm_large").unwrap();
    let source = mysql("tm_large");
    source
        .execute(
            "CREATE TABLE big (id INT AUTO_INCREMENT PRIMARY KEY, name VARCHAR(40), amount DECIMAL(12,2), at DATETIME);
             INSERT INTO big (name, amount, at) VALUES ('a', 1.5, '2024-01-01 00:00:00');",
        )
        .unwrap();
    for _ in 0..18 {
        source.execute("INSERT INTO big (name, amount, at) SELECT CONCAT('name ', id), id / 7, NOW() FROM big").unwrap();
    }
    let rows = match one(source.as_ref(), "SELECT COUNT(*) FROM big") {
        Value::Int(n) => n,
        other => panic!("{other:?}"),
    };
    let target = postgres();
    for writing in [1, Options::default().writers] {
        target.execute("DROP SCHEMA IF EXISTS large CASCADE").unwrap();
        let options = Options { schema: "large".into(), writers: writing, ..Default::default() };
        let (scans, never) = (&mut Scans::new(), &AtomicBool::new(false));
        let mut heard = |_: &str, _, _| {};
        let plan = tm_migrate::prepare(source.as_ref(), target.as_ref(), &options, None, scans, never, &mut heard);
        let plan = plan.unwrap();
        let (stop, status) = (AtomicBool::new(false), Mutex::new(Status::default()));
        let extra = writers(&options);
        let job = Run {
            source: source.as_ref(),
            readers: Vec::new(),
            target: target.as_ref(),
            writers: extra.iter().map(|w| w.as_ref()).collect(),
            plan: &plan,
            stop: &stop,
            status: &status,
        };
        let started = std::time::Instant::now();
        assert_eq!(run(&job, &mut Checkpoint::default(), &mut |_| {}).unwrap(), Outcome::Finished);
        let seconds = started.elapsed().as_secs_f64();
        eprintln!("{writing} writing: {rows} rows in {seconds:.2}s, {:.0} rows/s", rows as f64 / seconds);
        assert_eq!(one(target.as_ref(), "SELECT count(*) FROM large.big"), Value::Int(rows));
    }
    admin.execute("DROP DATABASE tm_large").unwrap();
    target.execute("DROP SCHEMA large CASCADE").unwrap();
}

/// Enum labels keep their case, a default among them (MySQL reports a
/// column's type in capitals or not as it was written).
#[test]
#[ignore = "needs MySQL and PostgreSQL servers"]
fn keeps_enum_labels_case() {
    let admin = mysql("");
    admin.execute("DROP DATABASE IF EXISTS tm_enum").unwrap();
    admin.execute("CREATE DATABASE tm_enum").unwrap();
    let source = mysql("tm_enum");
    source
        .execute(
            "CREATE TABLE business_wallets (
               id INT PRIMARY KEY,
               status ENUM('ACTIVE','Frozen','closed') NOT NULL DEFAULT 'ACTIVE'
             );
             INSERT INTO business_wallets VALUES (1, 'ACTIVE'), (2, 'Frozen'), (3, 'closed');",
        )
        .unwrap();
    let target = postgres();
    target.execute("DROP SCHEMA IF EXISTS wallets CASCADE").unwrap();
    let options = Options { schema: "wallets".into(), ..Default::default() };
    let (scans, never) = (&mut Scans::new(), &AtomicBool::new(false));
    let mut heard = |_: &str, _, _| {};
    let plan = tm_migrate::prepare(source.as_ref(), target.as_ref(), &options, None, scans, never, &mut heard).unwrap();
    let (stop, status) = (AtomicBool::new(false), Mutex::new(Status::default()));
    let extra = writers(&options);
    let job = Run {
        source: source.as_ref(),
        readers: Vec::new(),
        target: target.as_ref(),
        writers: extra.iter().map(|w| w.as_ref()).collect(),
        plan: &plan,
        stop: &stop,
        status: &status,
    };
    assert_eq!(run(&job, &mut Checkpoint::default(), &mut |_| {}).unwrap(), Outcome::Finished);
    let labels = "SELECT string_agg(e::text, ',' ORDER BY e) \
                  FROM unnest(enum_range(NULL::wallets.business_wallets_status_enum)) e";
    assert_eq!(one(target.as_ref(), labels), Value::Text("ACTIVE,Frozen,closed".into()));
    let rows = "SELECT string_agg(status::text, ',' ORDER BY id) FROM wallets.business_wallets";
    assert_eq!(one(target.as_ref(), rows), Value::Text("ACTIVE,Frozen,closed".into()));
    target.execute("INSERT INTO wallets.business_wallets (id) VALUES (4)").unwrap();
    let added = "SELECT status::text FROM wallets.business_wallets WHERE id = 4";
    assert_eq!(one(target.as_ref(), added), Value::Text("ACTIVE".into()), "the default");
    admin.execute("DROP DATABASE tm_enum").unwrap();
    target.execute("DROP SCHEMA wallets CASCADE").unwrap();
}

#[test]
#[ignore = "needs MySQL and PostgreSQL servers"]
fn copies_tables_at_once_and_resumes() {
    let admin = mysql("");
    admin.execute("DROP DATABASE IF EXISTS tm_lanes").unwrap();
    admin.execute("CREATE DATABASE tm_lanes CHARACTER SET utf8mb4").unwrap();
    let source = compressed("tm_lanes");
    let status_of = |db: &dyn Database, name: &str| {
        let result = db.execute(&format!("SHOW SESSION STATUS LIKE '{name}'")).unwrap();
        result.rows.into_iter().next().and_then(|row| row.into_iter().nth(1)).unwrap()
    };
    assert_eq!(status_of(source.as_ref(), "Compression"), Value::from("ON"));
    let mariadb = matches!(one(source.as_ref(), "SELECT VERSION()"), Value::Text(v) if v.to_lowercase().contains("mariadb"));
    source
        .execute(if mariadb { "SET SESSION max_recursive_iterations = 10000" } else { "SET SESSION cte_max_recursion_depth = 10000" })
        .unwrap();
    source.execute(FIXTURE).unwrap();
    let target = postgres();
    target.execute("DROP SCHEMA IF EXISTS lanes CASCADE").unwrap();
    let options = Options { schema: "lanes".into(), batch_size: 100, readers: 3, ..Default::default() };
    let (scans, never) = (&mut Scans::new(), &AtomicBool::new(false));
    let mut heard = |_: &str, _, _| {};
    let plan = tm_migrate::prepare(source.as_ref(), target.as_ref(), &options, None, scans, never, &mut heard).unwrap();

    // Stopped part way, with several tables part copied, then resumed.
    let mut checkpoint = Checkpoint::default();
    for stop_at in [Some(1000), None] {
        let source = compressed("tm_lanes");
        let readers: Vec<_> = (1..options.readers).map(|_| compressed("tm_lanes")).collect();
        let extra = writers(&options);
        let (stop, status) = (AtomicBool::new(false), Mutex::new(Status::default()));
        let job = Run {
            source: source.as_ref(),
            readers: readers.iter().map(|r| r.as_ref()).collect(),
            target: target.as_ref(),
            writers: extra.iter().map(|w| w.as_ref()).collect(),
            plan: &plan,
            stop: &stop,
            status: &status,
        };
        let outcome = run(&job, &mut checkpoint, &mut |c| {
            if stop_at.is_some_and(|n| c.tables.values().map(|t| t.copied).sum::<u64>() >= n) {
                stop.store(true, Ordering::SeqCst);
            }
        })
        .unwrap();
        let status = status.lock().unwrap();
        assert!(!status.log.iter().any(|l| l.error), "{:#?}", status.log);
        assert!(status.log.iter().any(|l| l.text.starts_with("Copying 3 tables at once")), "{:#?}", status.log);
        match stop_at {
            Some(_) => {
                assert_eq!(outcome, Outcome::Stopped);
                let part = checkpoint.tables.values().filter(|t| !t.done && t.copied > 0).count();
                assert!(part >= 1, "{:#?}", checkpoint.tables);
            }
            None => {
                assert_eq!(outcome, Outcome::Finished);
                assert!(status.log.iter().any(|l| l.text.starts_with("Copied orders: ")), "{:#?}", status.log);
            }
        }
        for reader in [&source].into_iter().chain(&readers) {
            assert_eq!(status_of(reader.as_ref(), "Compression"), Value::from("ON"));
        }
    }
    let pg = target.as_ref();
    for (table, rows) in [("users", 3), ("orders", 2500), ("items", 900), ("log", 1234)] {
        assert_eq!(one(pg, &format!("SELECT count(*) FROM lanes.{table}")), Value::Int(rows), "{table}");
    }
    let sum = "SELECT sum(id)::bigint FROM lanes.orders";
    assert_eq!(one(pg, sum), one(source.as_ref(), "SELECT CAST(SUM(id) AS SIGNED) FROM orders"));
    admin.execute("DROP DATABASE tm_lanes").unwrap();
    pg.execute("DROP SCHEMA lanes CASCADE").unwrap();
}
