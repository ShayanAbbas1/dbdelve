//! Linux release parity checks. The runner starts a fresh test process for
//! each sample group so worker memory and allocator reuse are both visible.
use super::{
    CancelToken, Connection, ConnectionConfig, Feed, Fetch, QueryResult, RelationKind, Target,
    conformance,
};
use ring::digest::{Context, SHA256};
use std::{
    env,
    fs::File,
    io, thread,
    time::{Duration, Instant},
};

fn required(key: &str) -> String {
    env::var(key).unwrap_or_else(|_| panic!("missing {key}"))
}

fn fixture(id: &str) -> (ConnectionConfig, &'static str, &'static str) {
    match id {
        "oracle" => (
            ConnectionConfig::Oracle(conformance::oracle::live_config()),
            "SELECT 1 FROM DUAL",
            "SELECT LEVEL AS n, 'sample-' || TO_CHAR(LEVEL) AS label FROM DUAL CONNECT BY LEVEL <= 100000 ORDER BY n",
        ),
        "databricks" => (
            ConnectionConfig::Databricks(conformance::databricks::live_config()),
            "SELECT 1",
            "SELECT id, CONCAT('sample-', CAST(id AS STRING)) AS label FROM range(100000) ORDER BY id",
        ),
        "redis" => (
            ConnectionConfig::Redis(conformance::redis::live_config()),
            "ECHO probe",
            r#"EVAL_RO "local t = {} for i = 1, 100000 do t[i] = 'sample-' .. i end return t" 0"#,
        ),
        "mongodb" => (
            ConnectionConfig::MongoDb(conformance::mongo::live_config()),
            "db.events.find({_id: 1})",
            "db.events.find({}).sort({_id: 1}).limit(100000)",
        ),
        "clickhouse" => (
            ConnectionConfig::ClickHouse(conformance::clickhouse::live_config()),
            "SELECT 1",
            "SELECT number, concat('sample-', toString(number)) AS label FROM numbers(100000) ORDER BY number",
        ),
        "turso" => (
            ConnectionConfig::Turso {
                path: required("DBDELVE_BENCH_FILE"),
                statement_timeout: 60,
            },
            "SELECT 1",
            "SELECT n, label FROM samples ORDER BY n",
        ),
        "snowflake" => (
            ConnectionConfig::Snowflake(conformance::snowflake::live_config()),
            "SELECT 1",
            "SELECT n, CONCAT('sample-', TO_VARCHAR(n)) AS label FROM (SELECT ROW_NUMBER() OVER (ORDER BY SEQ4()) AS n FROM TABLE(GENERATOR(ROWCOUNT => 100000))) ORDER BY n",
        ),
        _ => panic!("unsupported driver"),
    }
}

// Only the user-visible contract belongs here. The selected package and
// connection settings are intentionally absent.
fn capabilities(target: Target) -> serde_json::Value {
    let engine = target.engine;
    serde_json::json!({
        "abilities": format!("{:?}", target.abilities()),
        "fields": format!("{:?}", target.fields()),
        "levels": format!("{:?}", target.levels()),
        "pages": engine.pages(),
        "pages_by_key": engine.pages_by_key(),
        "sorts_on_server": engine.sorts_on_server(),
        "row_edits": target.row_edits(),
        "edits_rows": target.edits_rows(),
        "edits_relations": target.edits_relations(),
        "edits_query_rows": target.edits_query_rows(),
        "verifies_applies": target.verifies_applies(),
        "takes_inserts": target.takes_inserts(RelationKind::Table),
        "takes_imports": target.takes_imports(RelationKind::Table),
        "draws_diagrams": target.draws_diagrams(),
        "holds_read_only": engine.holds_read_only(),
        "agent_reads_are_held": engine.agent_reads_are_held(),
        "opens_write_batch": engine.transaction_start().is_some(),
        "begins_transaction": engine.begins_transaction().is_some(),
        "takes_proxy": target.takes_proxy(),
        "takes_client_certificate": target.takes_client_certificate(),
        "takes_password_command": target.takes_password_command(),
        "takes_aws_iam": target.takes_aws_iam(),
        "takes_ssm_tunnel": target.takes_ssm_tunnel(),
        "takes_k8s_tunnel": target.takes_k8s_tunnel(),
        "takes_cloud_sql": target.takes_cloud_sql(),
        "takes_startup_script": target.takes_startup_script(),
    })
}

// Hash after the stopwatch stops. Avoid allocating a second result-sized
// buffer and include the column types, cell tags and edit metadata.
struct Digest(Context);
impl io::Write for Digest {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn fingerprint(mut result: QueryResult, expected: usize) -> Vec<u8> {
    assert_eq!(result.rows.len(), expected);
    assert!(result.rest.is_empty() && result.stopped.is_none() && result.capped_from.is_none());
    result.elapsed = Duration::ZERO;
    let mut digest = Digest(Context::new(&SHA256));
    serde_json::to_writer(io::BufWriter::new(&mut digest), &result).unwrap();
    digest.0.finish().as_ref().to_vec()
}

fn large_read(db: &Connection, sql: &str) -> (Duration, Duration, QueryResult) {
    let feed = Feed::bounded(4096);
    let start = Instant::now();
    thread::scope(|scope| {
        let query = scope.spawn(|| {
            db.query(
                sql,
                &CancelToken::default(),
                Fetch {
                    feed: Some(&feed),
                    ..Default::default()
                },
            )
        });
        let mut first = None;
        let mut rows = Vec::new();
        // Take once after completion as well. A non-streaming engine sends
        // its rows in QueryResult and first paint waits for the whole reply.
        loop {
            let done = query.is_finished();
            let batch = feed.take();
            if !batch.rows.is_empty() {
                first.get_or_insert_with(|| start.elapsed());
                rows.extend(batch.rows);
            }
            if done {
                break;
            }
            thread::sleep(Duration::from_micros(250));
        }
        let mut result = query.join().unwrap().expect("large query");
        let elapsed = start.elapsed();
        if !rows.is_empty() {
            assert!(result.rows.is_empty());
            result.rows = rows;
        }
        (first.unwrap_or(elapsed), elapsed, result)
    })
}

#[test]
#[ignore = "run dev/driver-benchmark.py with paired release test executables"]
fn paired_workload() {
    let driver = required("DBDELVE_BENCH_DRIVER");
    let (config, small, large) = fixture(&driver);
    let target = config.target();
    let mode = match target.driver_id() {
        None => "bundled",
        Some(id) => {
            assert_eq!(id, driver);
            "desktop"
        }
    };
    assert_eq!(mode, required("DBDELVE_BENCH_MODE"));
    let start = Instant::now();
    let db = Connection::open(config).expect("connect to benchmark fixture");
    let open_us = start.elapsed().as_micros();
    let warm = || {
        db.query(small, &CancelToken::default(), Fetch::default())
            .expect("small query")
    };
    let small_digest = fingerprint(warm(), 1);
    let mut warm_us = Vec::new();
    for _ in 0..20 {
        let start = Instant::now();
        let result = warm();
        warm_us.push(start.elapsed().as_micros());
        assert_eq!(fingerprint(result, 1), small_digest);
    }
    let large_digest = fingerprint(large_read(&db, large).2, 100_000);
    let mut first_us = Vec::new();
    let mut total_us = Vec::new();
    for _ in 0..3 {
        let (first, total, result) = large_read(&db, large);
        first_us.push(first.as_micros());
        total_us.push(total.as_micros());
        assert_eq!(fingerprint(result, 100_000), large_digest);
    }
    let output = serde_json::json!({
        "driver":driver, "mode":mode, "debug":cfg!(debug_assertions),
        "capabilities": capabilities(target),
        "small_digest":small_digest, "large_digest":large_digest,
        "open_us":open_us, "warm_us":warm_us, "first_us":first_us, "total_us":total_us,
    });
    serde_json::to_writer(
        File::create_new(required("DBDELVE_BENCH_RESULT")).unwrap(),
        &output,
    )
    .unwrap();
}
