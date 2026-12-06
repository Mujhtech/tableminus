//! The server's process list, as TablePlus shows it: each session, who
//! holds it and what it runs; a query can be cancelled, or its session
//! ended. The list's first column is the id the statements take.

use tm_core::Dialect;

use crate::{SchemaError, refuse};

/// The statement listing `d`'s sessions, but not the one asking.
pub fn process_list(d: Dialect) -> Option<&'static str> {
    Some(match d {
        Dialect::Postgres => {
            "SELECT pid AS \"Id\", usename AS \"User\", client_addr::text AS \"Host\", datname AS \"Database\", \
             state AS \"State\", EXTRACT(EPOCH FROM now() - query_start)::bigint AS \"Time\", \
             wait_event AS \"Waiting on\", query AS \"Query\" \
             FROM pg_stat_activity WHERE backend_type = 'client backend' AND pid <> pg_backend_pid() \
             ORDER BY query_start NULLS LAST"
        }
        Dialect::Mysql => {
            "SELECT ID AS Id, USER AS User, HOST AS Host, DB AS `Database`, COMMAND AS Command, TIME AS Time, \
             STATE AS State, INFO AS Query FROM information_schema.PROCESSLIST WHERE ID <> CONNECTION_ID() \
             ORDER BY TIME DESC"
        }
        Dialect::SqlServer => {
            "SELECT s.session_id AS Id, s.login_name AS [User], s.host_name AS Host, \
             DB_NAME(s.database_id) AS [Database], COALESCE(r.status, s.status) AS State, \
             DATEDIFF(SECOND, COALESCE(r.start_time, s.last_request_start_time), GETDATE()) AS Time, \
             r.wait_type AS [Waiting on], t.text AS Query \
             FROM sys.dm_exec_sessions s LEFT JOIN sys.dm_exec_requests r ON r.session_id = s.session_id \
             OUTER APPLY sys.dm_exec_sql_text(r.sql_handle) t \
             WHERE s.is_user_process = 1 AND s.session_id <> @@SPID ORDER BY Time DESC"
        }
        // Queries, not sessions: each HTTP request is one.
        Dialect::ClickHouse => {
            "SELECT query_id AS Id, user AS User, toString(address) AS Host, current_database AS Database, \
             round(elapsed) AS Time, query AS Query FROM system.processes WHERE query_id != queryID() \
             ORDER BY elapsed DESC"
        }
        _ => return None,
    })
}

/// Whether `d` can stop a query and leave its session open. SQL Server's
/// `KILL` ends the session; ClickHouse has no sessions to end.
pub fn cancels_queries(d: Dialect) -> bool {
    matches!(d, Dialect::Postgres | Dialect::Mysql | Dialect::ClickHouse)
}

/// Whether `d` can end a session.
pub fn ends_sessions(d: Dialect) -> bool {
    matches!(d, Dialect::Postgres | Dialect::Mysql | Dialect::SqlServer)
}

/// Stop what session `id` runs (`end` false), or end the session.
pub fn kill_process(d: Dialect, id: &str, end: bool) -> Result<String, SchemaError> {
    let numeric = !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit());
    if d != Dialect::ClickHouse && !numeric {
        return refuse(format!("“{id}” isn't a session id"));
    }
    if (end && !ends_sessions(d)) || (!end && !cancels_queries(d)) {
        return refuse(match end {
            true => "this server's sessions can't be ended from here",
            false => "this server can't stop a query without ending its session",
        });
    }
    Ok(match (d, end) {
        (Dialect::Postgres, false) => format!("SELECT pg_cancel_backend({id})"),
        (Dialect::Postgres, true) => format!("SELECT pg_terminate_backend({id})"),
        (Dialect::Mysql, false) => format!("KILL QUERY {id}"),
        (Dialect::Mysql, true) => format!("KILL CONNECTION {id}"),
        (Dialect::SqlServer, _) => format!("KILL {id}"),
        (Dialect::ClickHouse, _) => format!("KILL QUERY WHERE query_id = {} SYNC", d.quote_str(id)),
        _ => return refuse("this server has no process list"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn processes_are_listed_and_killed_per_engine() {
        assert!(process_list(Dialect::Postgres).unwrap().contains("pg_stat_activity"));
        assert!(process_list(Dialect::Sqlite).is_none());
        assert_eq!(kill_process(Dialect::Postgres, "42", false).unwrap(), "SELECT pg_cancel_backend(42)");
        assert_eq!(kill_process(Dialect::Mysql, "42", true).unwrap(), "KILL CONNECTION 42");
        assert_eq!(kill_process(Dialect::SqlServer, "53", true).unwrap(), "KILL 53");
        assert!(kill_process(Dialect::SqlServer, "53", false).is_err());
        assert!(kill_process(Dialect::Mysql, "1; DROP TABLE t", false).is_err());
        assert_eq!(
            kill_process(Dialect::ClickHouse, "a'b", false).unwrap(),
            "KILL QUERY WHERE query_id = 'a''b' SYNC"
        );
    }

    /// Against the servers whose URLs `TM_TEST_POSTGRES`, `TM_TEST_MYSQL`
    /// and `TM_TEST_SQLSERVER` hold: a session sleeping on a second
    /// connection is listed, then killed, and its query ends.
    #[test]
    fn sleeping_sessions_are_listed_and_killed_on_live_servers() {
        use std::time::{Duration, Instant};
        use tm_core::ConnectionConfig;

        for (var, sleep) in [
            ("TM_TEST_POSTGRES", "SELECT pg_sleep(60)"),
            ("TM_TEST_MYSQL", "SELECT SLEEP(60)"),
            ("TM_TEST_SQLSERVER", "WAITFOR DELAY '00:01:00'"),
        ] {
            let Ok(url) = std::env::var(var) else {
                continue;
            };
            let mut config = ConnectionConfig::from_url(&url).unwrap();
            config.options.insert("trust_cert".into(), "true".into());
            let db = tm_connect::connect(&config).unwrap();
            let sleeper = tm_connect::connect(&config).unwrap();
            let started = Instant::now();
            let thread = std::thread::spawn(move || sleeper.execute(sleep).map(|_| ()));
            let d = db.dialect();
            let id = (0..50)
                .find_map(|_| {
                    std::thread::sleep(Duration::from_millis(100));
                    let list = db.execute(process_list(d).unwrap()).unwrap();
                    assert_eq!(list.columns[0], "Id", "{var}");
                    let query = list.columns.iter().position(|c| c == "Query").unwrap();
                    list.rows.iter().find(|row| row[query].to_string().contains(sleep)).map(|row| row[0].to_string())
                })
                .unwrap_or_else(|| panic!("{var}: the sleeping session isn't listed"));
            // Cancel where a session can stay; SQL Server ends it.
            db.execute(&kill_process(d, &id, !cancels_queries(d)).unwrap()).unwrap();
            let _ = thread.join().unwrap();
            assert!(started.elapsed() < Duration::from_secs(30), "{var}: the query ran on");
        }
    }
}
