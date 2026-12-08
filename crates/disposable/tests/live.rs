//! Against Docker on this Mac:
//! `cargo test -p tm-disposable --test live -- --ignored --nocapture`.
//! It makes containers of its own and removes them; it touches no other.

use std::{process::Command, time::Duration};

use tm_core::{ConnectionConfig, Database};
use tm_disposable::{Docker, Engine, Spec, container_of, copy_schema};

/// Removes what the test made, however it ends.
struct Made<'a> {
    docker: &'a Docker,
    containers: Vec<String>,
}

impl Made<'_> {
    fn create(&mut self, engine: Engine, name: &str, database: &str) -> ConnectionConfig {
        let spec = Spec { engine, name: name.into(), database: database.into(), lifetime: Duration::from_secs(600) };
        let config = self.docker.create(&spec, |step| eprintln!("{name}: {step}")).unwrap();
        self.containers.push(container_of(&config).unwrap().to_string());
        config
    }
}

impl Drop for Made<'_> {
    fn drop(&mut self) {
        for name in &self.containers {
            self.docker.remove(name).ok();
        }
    }
}

fn count(db: &dyn Database, table: &str) -> String {
    db.execute(&format!("SELECT COUNT(*) FROM {table}")).unwrap().rows[0][0].to_string()
}

fn run_all(db: &dyn Database, statements: &[&str]) {
    for sql in statements {
        db.execute(sql).unwrap_or_else(|err| panic!("{sql}: {err:#}"));
    }
}

fn docker_cli(args: &[&str]) -> bool {
    Command::new("docker").args(args).output().is_ok_and(|out| out.status.success())
}

#[test]
#[ignore]
fn disposable_databases_on_docker() {
    let docker = Docker::find().unwrap();
    docker.check().unwrap();
    let mut made = Made { docker: &docker, containers: Vec::new() };

    // Postgres: a copy carries schemas, extensions, enums, keys and views,
    // and no rows.
    let source = made.create(Engine::Postgres, "tm live pg", "shop");
    assert_eq!((source.host.as_str(), source.user.as_str()), ("127.0.0.1", "postgres"));
    assert_eq!(source.database, "shop");
    let from = tm_connect::session(&source).unwrap();
    run_all(&*from, &[
        "CREATE EXTENSION citext",
        "CREATE SCHEMA crm",
        "CREATE TYPE mood AS ENUM ('happy', 'sad')",
        "CREATE TABLE users (id serial PRIMARY KEY, email citext UNIQUE NOT NULL, mood mood DEFAULT 'happy')",
        "CREATE TABLE orders (id bigserial PRIMARY KEY, user_id int NOT NULL REFERENCES users (id), \
         total numeric(10,2))",
        "CREATE INDEX orders_user ON orders (user_id)",
        "CREATE TABLE crm.notes (id int PRIMARY KEY, body text)",
        "CREATE VIEW big_orders AS SELECT * FROM orders WHERE total > 100",
        "INSERT INTO users (email) VALUES ('a@example.com'), ('b@example.com')",
        "INSERT INTO orders (user_id, total) VALUES (1, 150), (2, 20)",
    ]);
    let copy = made.create(Engine::Postgres, "tm live pg copy", "shop");
    let to = tm_connect::session(&copy).unwrap();
    assert_eq!(copy_schema(&*from, &*to, |step| eprintln!("copy: {step}")).unwrap(), 3);
    for table in ["users", "orders", "crm.notes", "big_orders"] {
        assert_eq!(count(&*to, table), "0", "{table}");
    }
    // Its sequences start again: the first user is 1.
    run_all(&*to, &[
        "INSERT INTO users (email, mood) VALUES ('A@example.com', 'sad')",
        "INSERT INTO orders (user_id, total) VALUES (1, 500)",
    ]);
    assert!(to.execute("INSERT INTO users (email) VALUES ('a@EXAMPLE.com')").is_err(), "citext stays unique");
    assert!(to.execute("INSERT INTO orders (user_id, total) VALUES (99, 1)").is_err(), "the foreign key came along");
    assert_eq!(count(&*to, "big_orders"), "1");

    // MySQL: the same database name, so views naming it work.
    let source = made.create(Engine::Mysql, "tm live mysql", "shop");
    assert_eq!(source.user, "root");
    let from = tm_connect::session(&source).unwrap();
    run_all(&*from, &[
        "CREATE TABLE users (id int AUTO_INCREMENT PRIMARY KEY, email varchar(100) UNIQUE NOT NULL)",
        "CREATE TABLE orders (id int AUTO_INCREMENT PRIMARY KEY, user_id int NOT NULL, total decimal(10,2), \
         FOREIGN KEY (user_id) REFERENCES users (id))",
        "CREATE VIEW big_orders AS SELECT * FROM orders WHERE total > 100",
        "INSERT INTO users (email) VALUES ('a@example.com')",
        "INSERT INTO orders (user_id, total) VALUES (1, 150)",
    ]);
    let copy = made.create(Engine::Mysql, "tm live mysql copy", "shop");
    let to = tm_connect::session(&copy).unwrap();
    assert_eq!(copy_schema(&*from, &*to, |step| eprintln!("copy: {step}")).unwrap(), 2);
    assert_eq!(count(&*to, "orders"), "0");
    assert!(to.execute("INSERT INTO orders (user_id, total) VALUES (99, 1)").is_err(), "the foreign key came along");
    run_all(&*to, &[
        "INSERT INTO users (email) VALUES ('a@example.com')",
        "INSERT INTO orders (user_id, total) VALUES (1, 500)",
    ]);
    assert_eq!(count(&*to, "big_orders"), "1");

    // Redis, stopped as Docker restarting stops it, and woken.
    let redis = made.create(Engine::Redis, "tm live redis", "");
    let db = tm_connect::session(&redis).unwrap();
    db.execute("SET greeting hello").unwrap();
    drop(db);
    let name = container_of(&redis).unwrap().to_string();
    assert!(docker_cli(&["stop", &name]));
    assert!(!docker.list().unwrap().iter().find(|c| c.name == name).unwrap().running);
    docker.wake(&redis).unwrap();
    let db = tm_connect::session(&redis).unwrap();
    assert_eq!(db.execute("PING").unwrap().rows.len(), 1);

    // All listed, with their engines.
    let listed = docker.list().unwrap();
    for name in &made.containers {
        let found = listed.iter().find(|c| &c.name == name).unwrap_or_else(|| panic!("{name} isn't listed"));
        assert!(found.running && found.expires.is_some() && found.engine.is_some(), "{found:?}");
    }

    // A container without the label is left alone.
    let stranger = format!("tm-disposable-stranger-{}", std::process::id());
    assert!(docker_cli(&["create", "--name", &stranger, "redis:8-alpine"]));
    let refused = docker.remove(&stranger).unwrap_err().to_string();
    assert!(docker_cli(&["rm", &stranger]), "it was still there");
    assert!(refused.contains("isn't one TableMinus made"), "{refused}");

    // Removed with their data.
    let names = std::mem::take(&mut made.containers);
    for name in &names {
        docker.remove(name).unwrap();
    }
    let listed = docker.list().unwrap();
    assert!(names.iter().all(|name| !listed.iter().any(|c| &c.name == name)));
    // Gone already is fine.
    docker.remove(&names[0]).unwrap();
}
