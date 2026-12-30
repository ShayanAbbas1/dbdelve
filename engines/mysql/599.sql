SHOW GLOBAL STATUS WHERE Variable_name IN (
    'Uptime', 'Threads_connected', 'Threads_running', 'Max_used_connections',
    'Aborted_connects', 'Connections', 'Questions', 'Queries', 'Slow_queries',
    'Bytes_received', 'Bytes_sent', 'Created_tmp_tables', 'Created_tmp_disk_tables',
    'Innodb_buffer_pool_reads', 'Innodb_buffer_pool_read_requests',
    'Innodb_row_lock_waits', 'Com_commit', 'Com_rollback'
);
SHOW GLOBAL VARIABLES WHERE Variable_name IN (
    'version', 'max_connections', 'max_allowed_packet', 'sql_mode',
    'transaction_isolation', 'tx_isolation', 'read_only', 'super_read_only',
    'innodb_buffer_pool_size', 'innodb_flush_log_at_trx_commit',
    'innodb_lock_wait_timeout', 'lock_wait_timeout', 'wait_timeout',
    'interactive_timeout', 'slow_query_log', 'long_query_time',
    'character_set_server', 'collation_server', 'time_zone', 'log_bin'
);