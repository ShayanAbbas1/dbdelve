//! These scenarios use the same application entry points in both layouts.
//! Only the release harness chooses where to find a worker.
use super::{
    CancelToken, Connection, ConnectionConfig, Engine, Fetch, QueryResult, RelationKind, SslMode,
    conformance::{self, Subject},
};
use crate::{
    explorer, export,
    filter::{self, Operator},
    import_rows::{self, Value},
    result_grid::ResultGrid,
    sql::{self, AgentVerdict, Mode, SortKey},
};

fn config(engine: Engine) -> ConnectionConfig {
    match engine {
        Engine::MongoDb => ConnectionConfig::MongoDb(conformance::mongo::live_config()),
        Engine::ClickHouse => ConnectionConfig::ClickHouse(conformance::clickhouse::live_config()),
        Engine::Oracle => ConnectionConfig::Oracle(conformance::oracle::live_config()),
        Engine::Databricks => ConnectionConfig::Databricks(conformance::databricks::live_config()),
        Engine::Redis => ConnectionConfig::Redis(conformance::redis::live_config()),
        Engine::Snowflake => ConnectionConfig::Snowflake(conformance::snowflake::live_config()),
        Engine::Turso => ConnectionConfig::Turso {
            path: std::env::var("dbdelve_TURSO_PATH").unwrap(),
            statement_timeout: 0,
        },
        _ => panic!("missing driver conformance configuration for {engine:?}"),
    }
}

fn read(connection: &Connection, text: &str) -> QueryResult {
    connection
        .query(text, &CancelToken::default(), Fetch::default())
        .unwrap()
}

pub(super) fn browse_and_export(subject: &Subject) {
    let engine = subject.target.engine;
    let db = &subject.connection;
    let (schema, table, key) = (subject.schema, subject.relation, subject.key);
    let structure = db.structure(schema, table).unwrap();
    let preview = |predicate: &str, offset| {
        explorer::preview_sql(engine, schema, table, predicate, Some(2), offset)
    };
    let browse = |statement: &str| {
        assert!(sql::is_generated_select(engine, statement), "{statement}");
        // The gate reads LIMIT before the workspace translates Oracle pages.
        let page = sql::paged(engine, statement, &structure.primary_key()).unwrap();
        db.generated(&page, &CancelToken::default(), None, None)
            .unwrap()
    };
    let (operator, value) = if engine.pages() {
        (Operator::Less, "900")
    } else {
        (Operator::StartsWith, "item:")
    };
    let kind = structure
        .columns
        .iter()
        .find(|col| col.name == key)
        .map(|col| col.data_type.as_str());
    let predicate = filter::filter_predicate(engine, key, kind, operator, value).unwrap();
    let mut page = browse(&preview(&predicate, 0));
    let index = page.columns.iter().position(|c| c.name == key).unwrap();
    if engine.sorts_on_server() {
        let order = SortKey {
            expression: filter::sort_expression(engine, &page.columns, index).unwrap(),
            ascending: false,
        };
        let sorted = sql::with_order_by(engine, &preview(&predicate, 1), &[order]).unwrap();
        page = browse(&sorted);
        let id = page.columns.iter().position(|c| c.name == key).unwrap();
        assert_eq!(page.rows.len(), 2);
        assert_eq!(page.rows[0].get(id), Some("2"));
        assert_eq!(page.rows[1].get(id), Some("1"));
    } else {
        // Redis scans all matches. Header clicks sort its grid locally.
        assert!(!engine.pages());
        assert!(page.rows.len() >= 2);
        assert!(
            page.rows
                .iter()
                .all(|row| row.get(index).unwrap().starts_with("item:"))
        );
        let mut grid = ResultGrid::new(page.clone(), Mode::ReadOnly);
        grid.sort_in_memory(vec![(index, true)]);
        assert_eq!(grid.take_rows()[0].get(index), Some("item:1"));
    }
    let csv = export::render_delimited(',', &page.columns, &page.rows);
    assert!(csv.lines().next().unwrap().contains(key));
    assert!(csv.contains(if engine.pages() { "alpha" } else { "item:1" }));

    if subject.target.draws_diagrams() {
        let graph = db.schema_graph(&[schema.into()]).unwrap();
        let node = graph
            .tables
            .iter()
            .find(|node| node.name.as_ref() == table)
            .unwrap();
        let id = node
            .columns
            .iter()
            .find(|col| col.name.as_ref() == key)
            .unwrap();
        assert!(!graph.types[id.type_label as usize].is_empty());
    }
    if subject.target.takes_imports(RelationKind::Table) {
        import_and_read_back(subject);
    }
}

// One key reserved in the disposable conformance seeds. This exercises the
// import sender and its gate without assuming support for SQL transactions.
fn import_and_read_back(subject: &Subject) {
    const ID: &str = "942";
    const LABEL: &str = "parity, λ's";
    let engine = subject.target.engine;
    let (schema, table, key) = (subject.schema, subject.relation, subject.key);
    let fixture = subject.fixture.as_ref().unwrap();
    let find = (fixture.find)(ID);
    let db = &subject.connection;
    assert!(
        read(db, &find).rows.is_empty(),
        "fixture id {ID} already in use"
    );
    let key_value = Value::Number(ID.into());
    let text = Value::Text(LABEL.into());
    let columns = [(key, fixture.types[0]), ("label", fixture.types[1])];
    let insert = sql::insert_rows(
        engine,
        schema,
        table,
        &columns,
        &[vec![Some(&key_value), Some(&text)]],
        false,
    )
    .unwrap();
    let types = columns.map(|(name, ty)| (name.to_string(), ty.to_string()));
    let delete = if engine == Engine::Oracle {
        None
    } else {
        let mut values = vec![(key, ID)];
        if engine == Engine::Databricks {
            values.push(("label", LABEL));
        }
        let keys = values.iter().map(|&(k, _)| k).collect::<Vec<_>>();
        let sql = sql::delete_row(engine, schema, table, &values, &types).unwrap();
        assert!(sql::is_generated_write_on(engine, &sql));
        assert!(sql::delete_matches_key_on(engine, &sql, &keys));
        Some(sql)
    };
    let send = |mode| {
        import_rows::send(
            db,
            subject.target,
            &insert,
            mode,
            &[],
            &CancelToken::default(),
        )
    };
    assert!(send(Mode::ReadOnly).is_err());
    assert!(read(db, &find).rows.is_empty());
    send(Mode::ReadWrite).unwrap();
    let rows = db.query(&find, &CancelToken::default(), Fetch::default());
    if let Some(delete) = delete {
        db.generated(&delete, &CancelToken::default(), None, None)
            .unwrap();
    } else {
        read(db, "ROLLBACK");
    }
    assert!(read(db, &find).rows.is_empty());
    let rows = rows.unwrap();
    assert_eq!(rows.rows.len(), 1);
    assert_eq!(rows.rows[0].get(0), Some(LABEL));
}

pub(super) fn agent_and_recovery(subject: &Subject) {
    let engine = subject.target.engine;
    let (probe, write) = match engine {
        Engine::MongoDb => (
            "db.conformance.find({_id: 1})",
            "db.conformance.insertOne({_id: 942})",
        ),
        Engine::Oracle => (
            "SELECT 1 FROM DUAL",
            r#"INSERT INTO "conformance" ("id", "label") VALUES (942, 'agent')"#,
        ),
        Engine::Redis => ("GET counter", "SET counter 99"),
        _ => ("SELECT 1", "INSERT INTO conformance (id) VALUES (942)"),
    };
    assert_eq!(
        sql::agent_gate(engine, probe, Mode::ReadOnly),
        AgentVerdict::Run
    );
    assert!(matches!(
        sql::agent_gate(engine, write, Mode::ReadOnly),
        AgentVerdict::Refuse(_)
    ));
    let verdict = sql::agent_gate(engine, write, Mode::ReadWrite);
    if engine == Engine::Oracle {
        // Oracle DML starts a transaction. Match the session refusal in
        // agent_gate_sql.snap even on a profile that permits human writes.
        assert_eq!(verdict, AgentVerdict::Refuse(sql::Refusal::Session));
    } else {
        assert!(matches!(verdict, AgentVerdict::Approve(..)), "{verdict:?}");
    }
    let agent = Connection::open_for_agent(config(engine)).unwrap();
    assert_eq!(read(&agent, probe).rows.len(), 1);
    if engine == Engine::ClickHouse {
        let refused = agent
            .query(
                "SELECT 1 SETTINGS readonly = 0",
                &CancelToken::default(),
                Fetch::default(),
            )
            .unwrap_err();
        assert!(
            refused.message.contains("Cannot modify 'readonly' setting"),
            "{refused}"
        );
    }
    if engine == Engine::Turso {
        // A no-op update is still a write even if it affects no rows.
        for handle in [agent.apart().unwrap(), agent] {
            let err = handle
                .query(
                    "UPDATE conformance SET label = label WHERE 1 = 0",
                    &CancelToken::default(),
                    Fetch::default(),
                )
                .unwrap_err();
            assert!(err.message.contains("query_only"), "{err}");
        }
    }
    let token = CancelToken::default();
    token.ask();
    assert!(
        subject
            .connection
            .query_alongside(probe, &token, Fetch::default(), true)
            .is_err()
    );
    // A service error is a normal terminal reply. The session must still
    // accept a query without a reconnect or an automatic retry.
    let invalid = match engine {
        Engine::Redis => "GET user:1", // A hash in the development seed.
        Engine::MongoDb => "db.conformance.find({$dbdelveUnknown: 1})",
        _ => "SELECT * FROM dbdelve_absent_parity_relation",
    };
    let error = subject
        .connection
        .query(invalid, &CancelToken::default(), Fetch::default())
        .unwrap_err();
    assert!(!error.lost_reply());
    assert!(!subject.connection.is_lost());
    assert_eq!(read(&subject.connection, probe).rows.len(), 1);
    let reopened = Connection::open(config(engine)).unwrap();
    assert_eq!(read(&reopened, probe).rows.len(), 1);
}

fn forwarded(engine: Engine, service: &str, port: u16, probe: &str) {
    let mut profile = config(engine);
    let server = profile.server_mut().unwrap();
    server.host = service.into();
    server.port = Some(port);
    server.ssh = super::ssh::live_bastion("dbdelve-bastion");
    server.ssm = None;
    let db = Connection::open(profile.clone()).unwrap();
    assert_eq!(read(&db, probe).rows.len(), 1);
    let mut rejected = profile.clone();
    let secret = "dbdelve-driver-parity-rejected";
    rejected.server_mut().unwrap().password = secret.into();
    let Err(error) = Connection::open(rejected) else {
        panic!("a bad password was accepted");
    };
    assert!(!error.message.contains(secret));
    // Dev services speak plaintext. An explicitly verified profile must
    // neither silently downgrade nor accept the forward as the server name.
    profile.server_mut().unwrap().sslmode = SslMode::VerifyFull;
    assert!(Connection::open(profile).is_err());
    assert_eq!(read(&db, probe).rows.len(), 1);
}

#[test]
#[ignore = "requires the compose bastion and Redis"]
fn live_ssh_driver_redis() {
    forwarded(Engine::Redis, "redis", 6379, "GET counter");
    let socks = super::proxy::live_socks5();
    let mut server = conformance::redis::live_config();
    server.host = "redis".into();
    server.port = Some(6379);
    server.proxy = Some(socks.proxy.clone());
    let db = Connection::open(ConnectionConfig::Redis(server)).unwrap();
    assert_eq!(read(&db, "GET counter").rows[0].get(0), Some("42"));
}

#[test]
#[ignore = "requires the compose bastion and ClickHouse"]
fn live_ssh_driver_clickhouse() {
    forwarded(Engine::ClickHouse, "clickhouse", 8123, "SELECT 1");
}

#[test]
#[ignore = "requires the compose bastion and MongoDB"]
fn live_ssh_driver_mongodb() {
    forwarded(
        Engine::MongoDb,
        "mongo",
        27017,
        "db.conformance.find({_id: 1})",
    );
}

#[test]
#[ignore = "requires the compose bastion and Oracle"]
fn live_ssh_driver_oracle() {
    forwarded(Engine::Oracle, "oracle", 1521, "SELECT 1 FROM DUAL");
}
