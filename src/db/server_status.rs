//! On-demand counters and configuration. Settings can hold credentials,
//! including for installed extensions. Select operational settings by name.

use super::{Engine, ServerReport, Target};

const fn status(sql: &'static str) -> ServerReport {
    ServerReport {
        label: "Server Status",
        aliases: "health metrics counters statistics uptime performance",
        sql,
    }
}

const fn variables(sql: &'static str) -> ServerReport {
    ServerReport {
        label: "Server Variables",
        aliases: "configuration settings parameters tuning",
        sql,
    }
}

const POSTGRES: &[ServerReport] = &[
    status(
        "SELECT datname, numbackends, xact_commit, xact_rollback,
       blks_read, blks_hit, temp_files, temp_bytes, deadlocks, stats_reset
FROM pg_catalog.pg_stat_database
WHERE datname IS NOT NULL
ORDER BY numbackends DESC, datname;",
    ),
    variables(
        "SELECT name, setting, unit, source, context, pending_restart
FROM pg_catalog.pg_settings
WHERE name IN (
    'server_version', 'max_connections', 'shared_buffers', 'work_mem',
    'maintenance_work_mem', 'effective_cache_size', 'max_wal_size', 'wal_level',
    'statement_timeout', 'lock_timeout', 'idle_in_transaction_session_timeout',
    'default_transaction_isolation', 'default_transaction_read_only',
    'max_parallel_workers', 'autovacuum', 'track_counts', 'TimeZone'
)
ORDER BY name;",
    ),
];

const MYSQL: &[ServerReport] = &[
    status(
        "SHOW GLOBAL STATUS WHERE Variable_name IN (
    'Uptime', 'Threads_connected', 'Threads_running', 'Max_used_connections',
    'Aborted_connects', 'Connections', 'Questions', 'Queries', 'Slow_queries',
    'Bytes_received', 'Bytes_sent', 'Created_tmp_tables', 'Created_tmp_disk_tables',
    'Innodb_buffer_pool_reads', 'Innodb_buffer_pool_read_requests',
    'Innodb_row_lock_waits', 'Com_commit', 'Com_rollback'
);",
    ),
    variables(
        "SHOW GLOBAL VARIABLES WHERE Variable_name IN (
    'version', 'max_connections', 'max_allowed_packet', 'sql_mode',
    'transaction_isolation', 'tx_isolation', 'read_only', 'super_read_only',
    'innodb_buffer_pool_size', 'innodb_flush_log_at_trx_commit',
    'innodb_lock_wait_timeout', 'lock_wait_timeout', 'wait_timeout',
    'interactive_timeout', 'slow_query_log', 'long_query_time',
    'character_set_server', 'collation_server', 'time_zone', 'log_bin'
);",
    ),
];

const SQL_SERVER: &[ServerReport] = &[
    status(
        "SELECT name, state_desc, user_access_desc, recovery_model_desc,
       is_read_only, compatibility_level, collation_name, create_date
FROM sys.databases
ORDER BY name;",
    ),
    variables(
        "SELECT name, CAST(value AS nvarchar(256)) AS configured_value,
       CAST(value_in_use AS nvarchar(256)) AS running_value,
       is_dynamic, is_advanced
FROM sys.configurations
ORDER BY name;",
    ),
];

const CLICKHOUSE: &[ServerReport] = &[
    status(
        "SELECT metric, value, description
FROM system.metrics
ORDER BY metric;",
    ),
    variables(
        "SELECT name, value, changed, description
FROM system.settings
WHERE name IN (
    'max_threads', 'max_memory_usage', 'max_execution_time', 'max_block_size',
    'max_result_rows', 'max_result_bytes', 'max_rows_to_read', 'max_bytes_to_read',
    'max_bytes_before_external_group_by', 'max_bytes_before_external_sort',
    'readonly', 'log_queries', 'use_query_cache'
)
ORDER BY name;",
    ),
];

const DUCKDB: &[ServerReport] = &[
    status(
        "SELECT tag, memory_usage_bytes, temporary_storage_bytes
FROM duckdb_memory()
ORDER BY memory_usage_bytes DESC, tag;",
    ),
    variables(
        "SELECT name, value, scope, description
FROM duckdb_settings()
WHERE name IN (
    'threads', 'memory_limit', 'max_temp_directory_size', 'default_order',
    'default_null_order', 'preserve_insertion_order', 'access_mode',
    'enable_external_access', 'enable_progress_bar', 'TimeZone'
)
ORDER BY name;",
    ),
];

pub(super) fn reports(target: Target) -> &'static [ServerReport] {
    match target.engine {
        Engine::Postgres => POSTGRES,
        Engine::MySql | Engine::MariaDb => MYSQL,
        Engine::SqlServer => SQL_SERVER,
        Engine::ClickHouse => CLICKHOUSE,
        Engine::DuckDb => DUCKDB,
        _ => &[],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{CancelToken, Connection, ConnectionConfig, Fetch};
    #[test]
    fn server_status_and_variables_have_bounded_configuration_scope() {
        for engine in [
            Engine::Postgres,
            Engine::MySql,
            Engine::MariaDb,
            Engine::SqlServer,
            Engine::ClickHouse,
            Engine::DuckDb,
        ] {
            let target = Target::built_in(engine);
            for label in ["Server Status", "Server Variables"] {
                let report = target
                    .server_reports()
                    .find(|item| item.label == label)
                    .unwrap();
                if matches!(engine, Engine::MySql | Engine::MariaDb)
                    || (label == "Server Variables" && engine != Engine::SqlServer)
                {
                    assert!(report.sql.contains(" IN ("), "{report:?}");
                }
            }
        }
    }

    fn check_reports(config: ConnectionConfig) {
        let target = config.target();
        let connection = Connection::open(config).unwrap();
        assert_eq!(reports(target).len(), 2);
        for report in reports(target) {
            let result = connection
                .query(report.sql, &CancelToken::default(), Fetch::default())
                .unwrap();
            assert!(
                !result.rows.is_empty() && result.columns.len() >= 2,
                "{report:?}"
            );
        }
    }

    #[test]
    fn duckdb_server_status_and_variables_run_in_memory() {
        check_reports(ConnectionConfig::duckdb(":memory:".into(), 0));
    }

    #[test]
    #[ignore = "requires the repository ClickHouse and SQL Server fixtures"]
    fn live_server_status_and_variables() {
        for name in ["dbdelve_CLICKHOUSE_URL", "dbdelve_MSSQL_URL"] {
            let url = std::env::var(name).expect(name);
            check_reports(ConnectionConfig::from_url(&url).unwrap());
        }
    }
}
