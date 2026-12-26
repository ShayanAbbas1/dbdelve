use crate::db::{Engine, ServerConfig, redis::config_from_url};
use crate::redis_cmd::browse::KEYS;

pub(in crate::db) fn live_config() -> ServerConfig {
    let url = std::env::var("dbdelve_REDIS_URL").expect("dbdelve_REDIS_URL is required");
    config_from_url(&url).expect("dbdelve_REDIS_URL should parse")
}

pub(super) fn conformance_subject() -> crate::db::conformance::Subject {
    crate::db::conformance::Subject {
        connection: crate::db::Connection::open(crate::db::ConnectionConfig::Redis(live_config()))
            .expect("connection should open"),
        target: crate::db::Target::built_in(Engine::Redis),
        schema: "db0",
        relation: KEYS,
        key: "key",
        columns: &["key", "type", "ttl", "value"],
        read: "SCAN 0 MATCH item:* COUNT 10".to_string(),
        endless_rows: None,
        endless: "SCAN 0 MATCH item:* COUNT 10",
        runaway: "BLPOP live:never 0",
        read_only_refusal: "",
        fixture: None,
        _guard: None,
    }
}

super::driver_suite!(
    "requires the repository development database configured through dbdelve_REDIS_URL",
    row_limit_stops_an_eligible_read,
    read_only_session_refuses_a_write,
    redis_key_edits_round_trip,
);

pub(super) fn redis_key_edits_round_trip(subject: &super::Subject) {
    use crate::db::{CancelToken, Fetch};
    use crate::result_grid::{NewValue, ResultGrid};
    use crate::{explorer, sql};

    const KEY: &str = "live:parity:grid";
    let db = subject.connection.on_database("db4").unwrap();
    let run = |text: &str| {
        db.query(text, &CancelToken::default(), Fetch::default())
            .unwrap()
    };
    let write = |text: &str| {
        assert!(sql::is_generated_write_on(Engine::Redis, text), "{text}");
        db.generated(text, &CancelToken::default(), None, None)
    };
    // SET NX leaves an existing key alone. A crash must not strand this
    // test's key in the shared fixture.
    let insert = sql::insert_row(
        Engine::Redis,
        "db4",
        KEYS,
        &[
            ("key", Some(KEY)),
            ("value", Some("first")),
            ("ttl", Some("90")),
        ],
        &[],
    )
    .unwrap();
    write(&insert).unwrap();
    let preview =
        explorer::preview_sql(Engine::Redis, "db4", KEYS, &format!("MATCH {KEY}"), None, 0);
    assert!(sql::is_generated_select(Engine::Redis, &preview));
    let result = db
        .generated(&preview, &CancelToken::default(), None, None)
        .unwrap();
    let mut grid = ResultGrid::new(result, sql::Mode::ReadWrite).with_engine(Engine::Redis);
    assert_eq!(grid.cell(0, 0), Some(KEY));
    assert!(grid.set_pending(0, 3, NewValue::Value("second".into())));
    let update = sql::update_batch(Engine::Redis, &grid.pending_updates()).unwrap();
    let get = format!("GET {KEY}");
    run("MULTI");
    let refused = write(&update).unwrap_err();
    assert!(refused.message.contains("EXEC or DISCARD"), "{refused}");
    run("DISCARD");
    assert_eq!(run(&get).rows[0].get(0), Some("first"));
    write(&update).unwrap();
    assert_eq!(run(&get).rows[0].get(0), Some("second"));
    let delete = sql::delete_row(
        Engine::Redis,
        "db4",
        KEYS,
        &[("key", KEY)],
        &grid.row_types(0),
    )
    .unwrap();
    assert!(sql::delete_matches_key_on(Engine::Redis, &delete, &["key"]));
    write(&delete).unwrap();
    assert_eq!(run(&get).rows[0].get(0), None);
}
