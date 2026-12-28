//! Use disposable copies of the SQLite development seed on the SSH host.
//! The shared write scenarios own specific ids in the conformance table.

use super::{
    CancelToken, Connection, ConnectionConfig, Engine, Fetch, RelationKind, conformance, graph,
};

#[test]
fn ssh_files_keep_their_own_destination_and_native_capabilities() {
    let user =
        ConnectionConfig::from_url("SQLITE+SSH://user%40org@production/srv/a%20b.db").unwrap();
    assert_eq!(user.endpoint(), "user@org@production:/srv/a b.db");
    for (scheme, engine) in [("sqlite", Engine::Sqlite), ("turso", Engine::Turso)] {
        let url = format!("{scheme}+ssh://reader@vps/srv/data%20%27%23.db");
        let profile = ConnectionConfig::from_url(&url).unwrap();
        assert_eq!(profile.engine(), engine);
        assert_eq!(profile.file(), None, "never a local file");
        assert_eq!(profile.endpoint(), "reader@vps:/srv/data '#.db");
        let target = profile.target();
        assert!(target.driver_id().is_none());
        assert!(target.edits_relations() && target.row_edits() && target.verifies_applies());
        assert!(target.copies_ddl() && target.draws_diagrams());
        assert!(target.takes_inserts(RelationKind::Table));
        assert!(target.takes_imports(RelationKind::Table));
        assert!(target.takes_startup_script());
        assert!(profile.agent_reads_are_held());
        let refusal = profile.agent_write_refusal().unwrap();
        assert!(refusal.contains("SSH destination"));
        let error = Connection::open_for_approved_write(profile.clone(), 5)
            .err()
            .unwrap();
        assert_eq!(error.message, refusal);
        assert!(!profile.retargets(&profile.clone().with_statement_timeout(5)));
        for other in [
            url.replace("reader@vps", "reader@other"),
            url.replace("data", "other"),
            url.replace("+ssh://reader@vps", "://"),
        ] {
            let changed = ConnectionConfig::from_url(&other).unwrap();
            assert!(profile.retargets(&changed));
            assert!(profile.needs_reconnect(&changed));
        }
    }
}

#[test]
fn an_invalid_ssh_destination_or_file_is_refused_before_launch() {
    for url in [
        "sqlite+ssh:///srv/data.db",
        "turso+ssh://user@-flag/a",
        "sqlite+ssh://host",
        "sqlite+ssh://host:22/file",
        "sqlite+ssh://a%3Bb/file",
        "sqlite+ssh://-F/srv/data.db",
        "sqlite+ssh://%2DoProxyCommand/srv/data.db",
        "turso+ssh://user:secret@host/srv/data.db",
        "turso+ssh://host%20name/srv/data.db",
        "sqlite+ssh://host/",
        "sqlite+ssh://host/data%00.db",
        "turso+ssh://host/data.db?mode=rwc",
    ] {
        assert!(ConnectionConfig::from_url(url).is_err(), "{url}");
    }
    assert!(
        ConnectionConfig::ssh_file(Engine::Sqlite, "host".into(), "relative.db".into(), 0).is_err()
    );
}

#[test]
#[ignore = "requires dbdelve_SSH_FILE_HOST, dbdelve_SSH_SQLITE_PATH and dbdelve_SSH_TURSO_PATH"]
fn live_ssh_files() {
    // The regular live suite runs all ignored tests against a bastion that
    // has no file worker. This one opts in with a separate host.
    let Ok(host) = std::env::var("dbdelve_SSH_FILE_HOST") else {
        return;
    };
    for (engine, variable) in [
        (Engine::Sqlite, "dbdelve_SSH_SQLITE_PATH"),
        (Engine::Turso, "dbdelve_SSH_TURSO_PATH"),
    ] {
        let config = ConnectionConfig::SshFile {
            engine,
            host: host.clone(),
            path: std::env::var(variable).unwrap_or_else(|_| panic!("{variable} is required")),
            statement_timeout: 15,
        };
        let subject = conformance::turso::file_subject(config.clone());
        conformance::connects(&subject);
        conformance::catalog_round_trip(&subject);
        conformance::structure_round_trip(&subject);
        conformance::query_round_trip(&subject);
        conformance::types_render_as_expected(&subject);

        let connection = &subject.connection;
        let diagram = connection.schema_graph(&["main".into()]).unwrap();
        graph::seed::assert_keys_read_back(&diagram);
        assert!(
            !connection
                .references("main", "accounts")
                .unwrap()
                .is_empty()
        );
        let composite = connection.incoming_keys("main", "orders").unwrap();
        assert_eq!(composite[0].referenced_columns, ["account_id", "number"]);
        let sql = crate::explorer::preview_sql(engine, "main", "accounts", "", Some(10), 0);
        let preview = connection
            .generated(&sql, &CancelToken::default(), None, None)
            .unwrap();
        let edit = preview.edit.expect("a keyed table must be editable");
        assert_eq!(edit.schema, "main");
        assert_eq!(edit.table, "accounts");
        assert_eq!(edit.keys.len(), 1);
        assert_eq!(edit.columns[edit.keys[0]].as_deref(), Some("id"));

        agent_sessions_are_isolated(config, connection);

        conformance::row_limit_stops_an_eligible_read(&subject);
        conformance::row_limit_drains_an_ineligible_read(&subject);
        conformance::capped_read_keeps_the_users_transaction(&subject);
        conformance::generated_writes_round_trip(&subject);
        conformance::generated_draft_round_trip(&subject);
        conformance::verified_draft_round_trip(&subject);
        if engine == Engine::Sqlite {
            conformance::verified_keyless_round_trip(&subject);
        }
        conformance::cancel_stops_a_long_query(&subject);

        let branch = connection.apart().unwrap();
        assert!(!connection.lost_after_query(true, true));
        let Connection::SshFile(_, session) = &branch else {
            panic!("expected a shared SSH worker");
        };
        session.disconnect_for_test();
        assert!(
            branch
                .query("SELECT 1", &CancelToken::default(), Fetch::default())
                .is_err()
        );
        assert!(connection.lost_after_query(true, true));
    }
}

fn agent_sessions_are_isolated(config: ConnectionConfig, writer: &Connection) {
    let engine = config.engine();
    assert!(Connection::open_for_agent(config.clone()).is_err());
    let reader = Connection::open_for_agent_on(config, Some(writer)).unwrap();
    let sibling = reader.apart().unwrap();
    let query = |session: &Connection, sql: &str| {
        session.query(sql, &CancelToken::default(), Fetch::default())
    };
    let read = "SELECT label FROM main.conformance WHERE id = 1";
    let write = "UPDATE main.conformance SET label = 'uncommitted' WHERE id = 1";
    let label = |session: &Connection| {
        query(session, read).unwrap().rows[0]
            .get(0)
            .unwrap()
            .to_owned()
    };

    // Turso must share the worker for the file lock, while keeping transactions
    // and the agent's query_only setting on separate connections.
    query(writer, "BEGIN").unwrap();
    query(writer, write).unwrap();
    assert_eq!(label(writer), "uncommitted");
    for session in [&reader, &sibling] {
        assert_eq!(label(session), "alpha");
    }
    query(writer, "ROLLBACK").unwrap();
    for session in [&reader, &sibling] {
        let refusal = query(session, write).expect_err("agent update succeeded");
        let reason = match engine {
            Engine::Sqlite => "readonly",
            Engine::Turso => "query_only",
            _ => unreachable!(),
        };
        assert!(refusal.message.contains(reason), "{refusal:?}");
        assert_eq!(label(session), "alpha");
    }
    assert_eq!(label(writer), "alpha");
}
