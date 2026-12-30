//! Server diagnostics open in ordinary query tabs. The same registry supplies
//! the connection menu, command palette and check at the point of dispatch.

use super::{Driver, Engine, Target};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ServerReport {
    pub label: &'static str,
    pub aliases: &'static str,
    pub sql: &'static str,
}

impl Target {
    pub(crate) fn server_reports(self) -> impl Iterator<Item = ServerReport> {
        reports(self)
            .iter()
            .copied()
            .chain(super::server_status::reports(self).iter().copied())
            .filter(move |_| self.driver == Driver::BuiltIn)
    }
}

const fn processes(sql: &'static str) -> ServerReport {
    ServerReport {
        label: "Process List",
        aliases: "activity sessions connections running queries processlist",
        sql,
    }
}

const fn blockers(sql: &'static str) -> ServerReport {
    ServerReport {
        label: "Blocking Sessions",
        aliases: "locks waits blockers blocked queries contention",
        sql,
    }
}

fn reports(target: Target) -> &'static [ServerReport] {
    match target.engine {
        Engine::Postgres => POSTGRES,
        Engine::MySql | Engine::MariaDb => MYSQL,
        Engine::SqlServer => SQL_SERVER,
        Engine::Oracle => ORACLE,
        Engine::ClickHouse => CLICKHOUSE,
        _ => &[],
    }
}

const POSTGRES: &[ServerReport] = &[
    processes(
        "SELECT pid, datname, usename, application_name, client_addr,
       state, wait_event_type, wait_event, xact_start, query_start, query
FROM pg_catalog.pg_stat_activity
ORDER BY CASE WHEN state = 'active' THEN 0 ELSE 1 END, query_start, pid;",
    ),
    // Ask the lock manager about actual waiters. Matching rows of pg_locks
    // by object alone misses queue order and conflicts between lock modes.
    blockers(
        "SELECT w.pid AS waiting_pid, b.pid AS blocking_pid, w.datname,
       w.wait_event, w.query_start AS waiting_query_start,
       w.usename AS waiting_user, w.query AS waiting_query,
       s.usename AS blocking_user, s.state AS blocking_state,
       s.xact_start AS blocking_transaction_start, s.query AS blocking_query
FROM pg_catalog.pg_stat_activity AS w
CROSS JOIN LATERAL pg_catalog.unnest(pg_catalog.pg_blocking_pids(w.pid)) AS b(pid)
LEFT JOIN pg_catalog.pg_stat_activity AS s ON s.pid = b.pid
WHERE w.wait_event_type = 'Lock'
ORDER BY w.query_start, w.pid, b.pid;",
    ),
];

const MYSQL: &[ServerReport] = &[
    processes("SHOW FULL PROCESSLIST;"),
    blockers(
        "SELECT waiting_pid, blocking_pid, wait_started, wait_age_secs,
       locked_table, locked_index, waiting_query, blocking_query
FROM sys.innodb_lock_waits
ORDER BY wait_started, waiting_pid, blocking_pid;",
    ),
];

const SQL_SERVER: &[ServerReport] = &[
    processes(
        "SELECT s.session_id, s.login_name, s.host_name, s.program_name,
       s.status AS session_status, DB_NAME(r.database_id) AS database_name,
       r.command, r.status AS request_status, r.total_elapsed_time AS elapsed_ms,
       r.cpu_time AS cpu_ms, r.wait_type, r.blocking_session_id, q.text AS batch_text
FROM sys.dm_exec_sessions AS s
LEFT JOIN sys.dm_exec_requests AS r ON r.session_id = s.session_id
OUTER APPLY sys.dm_exec_sql_text(r.sql_handle) AS q
WHERE s.is_user_process = 1
ORDER BY r.total_elapsed_time DESC, s.session_id;",
    ),
    blockers(
        "SELECT r.session_id AS waiting_session_id, r.blocking_session_id,
       DB_NAME(r.database_id) AS database_name, r.wait_type,
       r.wait_time AS wait_ms, r.wait_resource, q.text AS waiting_batch,
       s.login_name AS blocking_login, s.status AS blocking_status
FROM sys.dm_exec_requests AS r
LEFT JOIN sys.dm_exec_sessions AS s ON s.session_id = r.blocking_session_id
OUTER APPLY sys.dm_exec_sql_text(r.sql_handle) AS q
WHERE r.blocking_session_id <> 0
ORDER BY r.wait_time DESC, r.session_id;",
    ),
];

const ORACLE: &[ServerReport] = &[
    processes(
        "SELECT s.inst_id, s.sid, s.\"SERIAL#\", s.username, s.status,
       s.machine, s.program, s.sql_id, s.event, s.state, s.logon_time
FROM sys.gv_$session s
WHERE s.type = 'USER'
ORDER BY s.status, s.inst_id, s.sid;",
    ),
    blockers(
        "SELECT s.inst_id AS waiting_instance, s.sid AS waiting_session,
       s.blocking_instance, s.blocking_session, s.username, s.sql_id,
       s.event, s.seconds_in_wait
FROM sys.gv_$session s
WHERE s.blocking_session_status = 'VALID'
ORDER BY s.seconds_in_wait DESC, s.inst_id, s.sid;",
    ),
];

const CLICKHOUSE: &[ServerReport] = &[processes(
    "SELECT query_id, user, elapsed, read_rows, read_bytes,
       written_rows, written_bytes, memory_usage, query
FROM system.processes
ORDER BY elapsed DESC;",
)];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{CancelToken, Connection, ConnectionConfig, Fetch};
    use crate::sql;

    fn check_live(config: ConnectionConfig) {
        let target = config.target();
        let connection = Connection::open(config).unwrap();
        connection.set_read_only(true).unwrap();
        for report in target.server_reports() {
            let result = connection.query(report.sql, &CancelToken::default(), Fetch::default());
            // The compose account owns the development databases only. With
            // a monitoring account, exercise the lock view as well.
            if matches!(target.engine, Engine::MySql | Engine::MariaDb)
                && report.label == "Blocking Sessions"
                && result.as_ref().is_err_and(|error| {
                    error.message.contains("SELECT command denied")
                        && error.message.contains("innodb_lock_waits")
                })
            {
                continue;
            }
            let result = result.unwrap_or_else(|error| panic!("{}: {error}", report.label));
            assert!(!result.columns.is_empty());
            if report.label != "Blocking Sessions" {
                assert!(!result.rows.is_empty(), "expected report rows");
            }
        }
    }

    #[test]
    #[ignore = "requires the development Postgres server"]
    fn live_postgres_server_activity() {
        let config = crate::connection_config_from(&|name| std::env::var(name).ok())
            .unwrap()
            .expect("PGHOST and PGDATABASE must be set");
        check_live(config);
    }

    #[test]
    #[ignore = "requires the development MySQL server"]
    fn live_mysql_server_activity() {
        let url = std::env::var("dbdelve_MYSQL_URL").unwrap();
        check_live(ConnectionConfig::from_url(&url).unwrap());
    }

    #[test]
    #[ignore = "requires the development MariaDB server"]
    fn live_mariadb_server_activity() {
        let url = std::env::var("dbdelve_MARIADB_URL").unwrap();
        check_live(ConnectionConfig::from_url(&url).unwrap());
    }

    #[test]
    fn every_report_is_a_single_reviewable_read() {
        for engine in Engine::ALL {
            let mut labels = std::collections::HashSet::new();
            for report in Target::built_in(engine).server_reports() {
                assert!(labels.insert(report.label), "{engine:?} {report:?}");
                assert_eq!(
                    sql::queued_statements(engine, report.sql, None).len(),
                    1,
                    "{engine:?} {report:?}"
                );
                assert_eq!(
                    sql::classify(engine, report.sql),
                    sql::Verdict::READ,
                    "{engine:?} {report:?}"
                );
            }
        }
    }

    #[test]
    fn session_reports_require_the_native_catalog() {
        for engine in [
            Engine::Postgres,
            Engine::MySql,
            Engine::MariaDb,
            Engine::SqlServer,
            Engine::Oracle,
        ] {
            let target = Target::built_in(engine);
            for label in ["Process List", "Blocking Sessions"] {
                assert!(
                    target.server_reports().any(|r| r.label == label),
                    "{engine:?} {label}"
                );
            }
        }
        assert!(
            Target::built_in(Engine::ClickHouse)
                .server_reports()
                .any(|r| r.label == "Process List")
        );
        assert!(reports(Target::built_in(Engine::Sqlite)).is_empty());
        let plugin = Box::leak(Box::new(super::super::Plugin {
            id: "odbc".into(),
            name: "ODBC".into(),
            version: "1".into(),
            executable: "dbdelve-odbc".into(),
        }));
        let target = Target {
            engine: Engine::Postgres,
            driver: Driver::Plugin(plugin),
        };
        assert_eq!(target.server_reports().next(), None);
    }
}
