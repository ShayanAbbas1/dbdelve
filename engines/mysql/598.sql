SHOW FULL PROCESSLIST;
SELECT waiting_pid, blocking_pid, wait_started, wait_age_secs,
       locked_table, locked_index, waiting_query, blocking_query
FROM sys.innodb_lock_waits
ORDER BY wait_started, waiting_pid, blocking_pid;