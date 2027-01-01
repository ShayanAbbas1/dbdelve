use crate::db::{Engine, MongoConfig, SslMode, mongo::config_from_url};

/// The server the `live_` tests talk to, from `dbdelve_MONGO_URL`.
pub(in crate::db) fn live_config() -> MongoConfig {
    let url = std::env::var("dbdelve_MONGO_URL").expect("dbdelve_MONGO_URL is required");
    let mut config = config_from_url(&url).expect("dbdelve_MONGO_URL should parse");
    // The compose server speaks no TLS, and these tests are the one place
    // a plaintext connection is the point.
    config.server.sslmode = SslMode::Disable;
    config
}

/// A statement that runs for as long as nothing stops it: a second per
/// document of a million. Bounded on the server at a minute in case the
/// test fails to stop it.
pub(in crate::db) const SLOW: &str =
    "db.events.find({ $where: 'sleep(1000) || false' }).maxTimeMS(60000)";

pub(super) fn conformance_subject() -> crate::db::conformance::Subject {
    use crate::db::conformance::Fixture;
    const COLUMNS_BY_ID: [&str; 9] = [
        "_id", "label", "whole", "fraction", "ratio", "flag", "day", "moment", "bytes",
    ];
    crate::db::conformance::Subject {
        connection: crate::db::Connection::open(
            crate::db::ConnectionConfig::MongoDb(live_config()),
        )
        .expect("connection should open"),
        target: crate::db::Target::built_in(Engine::MongoDb),
        schema: "dbdelve_dev",
        relation: "conformance",
        key: "_id",
        columns: &COLUMNS_BY_ID,
        read: "db.conformance.find({_id: {$lt: 900}}).sort({_id: 1})".to_string(),
        endless_rows: None,
        endless: "db.events.find()",
        runaway: SLOW,
        read_only_refusal: "",
        fixture: Some(Fixture {
            types: &[
                "int", "string", "long", "decimal", "double", "bool", "date", "date", "binData",
            ],
            renders: &[
                ("flag", 0, "true"),
                ("flag", 1, "false"),
                ("day", 0, "2024-02-29T00:00:00.000Z"),
                ("day", 1, "1999-12-31T00:00:00.000Z"),
                ("moment", 0, "2024-02-29T12:34:56.000Z"),
                ("moment", 1, "1999-12-31T23:59:59.000Z"),
                ("bytes", 0, "BinData(0, 'AP8=')"),
                ("bytes", 1, "BinData(0, '3q2+7w==')"),
            ],
            find: Box::new(|key| {
                format!("db.conformance.find({{_id: {key}}}, {{label: 1, _id: 0}})")
            }),
        }),
        _guard: None,
    }
}

super::driver_suite!(
    "requires the repository development database configured through dbdelve_MONGO_URL",
    query_round_trip,
    types_render_as_expected,
    row_limit_stops_an_eligible_read,
    row_limit_drains_an_ineligible_read,
    read_only_session_refuses_a_write,
    generated_writes_round_trip,
    verified_draft_round_trip,
);

#[test]
#[ignore = "requires the repository development database configured through dbdelve_MONGO_URL"]
fn live_only_the_last_mongo_cursor_reaches_the_grid() {
    use crate::db::{Feed, Fetch};

    let subject = conformance_subject();
    let feed = Feed::default();
    let result = subject.run(
        "last cursor",
        "db.events.find().limit(700); db.events.find().sort({_id: 1}).limit(1025)",
        Fetch {
            feed: Some(&feed),
            ..Fetch::default()
        },
    );
    assert_eq!(result.rows.len(), 1025);
    assert_eq!(result.cell_types.len(), 1025);
    assert_eq!(result.rows_affected, Some(1025));
    assert!(result.edit.is_some());
    for (at, row) in result.rows.iter().enumerate() {
        assert_eq!(row.get(0).unwrap(), (at + 1).to_string());
        assert_eq!(result.cell_types[at][0], "long");
    }
}

// A standalone Mongo server applies one document at a time. Unlike the
// transactional SQL draft, the prefix before the first write error persists.
pub(super) fn ordered_draft_round_trip(subject: &super::Subject) {
    use crate::db::{
        ApplyOutcome, ApplyStage, CancelToken, Drift, Fetch, FetchedCell, StepKind, VerifiedStep,
    };
    use crate::mql;
    use crate::result_grid::{NewValue, PendingRow};
    use crate::sql::{DraftDelete, DraftInsert};
    use bson::oid::ObjectId;

    let connection = &subject.connection;
    let ran = |text: &str| subject.run("ordered_draft_round_trip", text, Fetch::default());
    let name = format!("dbdelve_test_{}", ObjectId::new());
    let collection = format!("db.getCollection('{name}')");
    let _scratch = super::Cleanup {
        connection,
        statements: vec![format!("{collection}.drop()")],
        rollback: false,
        read_write: false,
    };
    let count = || {
        let counted = ran(&format!("{collection}.countDocuments()"));
        counted.rows[0].get(0).unwrap().parse::<u64>().unwrap()
    };
    let cancel = CancelToken::default();
    let types = vec![
        ("_id".to_owned(), "int".to_owned()),
        ("name".to_owned(), "string".to_owned()),
    ];
    let delete = |id: i32| DraftDelete {
        schema: String::new(),
        table: name.clone(),
        keys: vec![("_id".into(), id.to_string())],
        null_keys: Vec::new(),
        types: types.clone(),
    };
    let update = |id: i32, to: &str| PendingRow {
        table: name.clone(),
        keys: vec![("_id".into(), id.to_string())],
        sets: vec![("name".into(), NewValue::Value(to.into()))],
        types: types.clone(),
        ..PendingRow::default()
    };
    let insert = |id: i32, who: &str| DraftInsert {
        schema: String::new(),
        table: name.clone(),
        columns: vec![
            ("_id".into(), Some(id.to_string())),
            ("name".into(), Some(who.into())),
        ],
        types: types.clone(),
    };
    let manifest = |id: i32| -> Vec<FetchedCell> {
        let read = ran(&format!("{collection}.find({{_id: {id}}})"));
        read.columns
            .iter()
            .enumerate()
            .map(|(at, column)| FetchedCell {
                column: column.name.clone(),
                text: read.rows[0].get(at).map(str::to_owned),
                cell_type: Some(read.cell_types[0][at].to_owned()),
                column_type: column.data_type.clone(),
            })
            .collect()
    };
    // The statements of a draft, each with the document it read as it was
    // fetched, handed over in the order the draft names them.
    let steps = |text: &str, mut befores: Vec<Vec<FetchedCell>>| -> Vec<VerifiedStep> {
        befores.reverse();
        text.lines()
            .map(|line| {
                let sql = line.strip_suffix(';').unwrap_or(line).to_owned();
                let kind = match (sql.contains(".insertOne("), sql.contains(".updateOne(")) {
                    (true, _) => StepKind::Insert,
                    (_, true) => StepKind::Update,
                    _ => StepKind::Delete,
                };
                let reread = mql::browse::row_reread(&sql);
                let before = match kind {
                    StepKind::Insert => Vec::new(),
                    _ => befores.pop().expect("a manifest for each document"),
                };
                VerifiedStep {
                    sql,
                    kind,
                    reread,
                    before,
                    read_back: None,
                    by_key: true,
                }
            })
            .collect()
    };
    let name_of = |id: i32| {
        let read = ran(&format!("{collection}.find({{_id: {id}}})"));
        (
            read.rows.len(),
            read.rows.first().and_then(|row| {
                read.columns
                    .iter()
                    .position(|column| column.name == "name")
                    .and_then(|at| row.get(at).map(str::to_owned))
            }),
        )
    };

    ran(&format!(
        "{collection}.insertMany([{{_id: 1, name: 'a'}}, {{_id: 2, name: 'b'}}, \
             {{_id: 3, name: 'c'}}])"
    ));

    // No step sends nothing and answers none applied.
    assert_eq!(
        connection.apply_verified(&[], &cancel),
        ApplyOutcome::Applied {
            affected: 0,
            read_backs: Vec::new()
        }
    );

    // A statement the gates never saw is refused before anything is sent,
    // the draft's other statements with it.
    let mut refused = steps(
        &mql::draft_batch(&[delete(1)], &[update(2, "bee")], &[]).unwrap(),
        vec![manifest(1), manifest(2)],
    );
    refused.push(VerifiedStep {
        sql: format!("{collection}.deleteMany({{}})"),
        kind: StepKind::Delete,
        reread: None,
        before: Vec::new(),
        read_back: None,
        by_key: true,
    });
    match connection.apply_verified(&refused, &cancel) {
        ApplyOutcome::Failed {
            stage: ApplyStage::Begin,
            ..
        } => {}
        other => panic!("a statement no gate admits was not refused: {other:?}"),
    }
    assert_eq!(count(), 3);

    // Delete 1, update 2, insert a second document with 3's `_id`: the
    // insert is the third statement and the one the server refuses.
    let draft = mql::draft_batch(&[delete(1)], &[update(2, "bee")], &[insert(3, "dup")]).unwrap();
    let outcome =
        connection.apply_verified(&steps(&draft, vec![manifest(1), manifest(2)]), &cancel);
    match outcome {
        ApplyOutcome::Failed {
            stage: ApplyStage::Write(2),
            error,
        } => assert!(error.message.contains("duplicate key"), "{}", error.message),
        other => panic!("the third statement was expected to fail: {other:?}"),
    }
    assert_eq!(name_of(1), (0, None), "the delete before it was applied");
    assert_eq!(name_of(2), (1, Some("bee".into())), "so was the update");
    assert_eq!(
        name_of(3),
        (1, Some("c".into())),
        "and C is the one document"
    );
    assert_eq!(count(), 2);

    // Fresh documents: delete one, update the other, each counted once.
    ran(&format!(
        "{collection}.insertMany([{{_id: 4, name: 'd'}}, {{_id: 5, name: 'e'}}])"
    ));
    let draft = mql::draft_batch(&[delete(4)], &[update(5, "five")], &[]).unwrap();
    let mut applying = steps(&draft, vec![manifest(4), manifest(5)]);
    applying[1].read_back = applying[1].reread.clone();
    match connection.apply_verified(&applying, &cancel) {
        ApplyOutcome::Applied {
            affected: 2,
            read_backs,
        } => match read_backs.as_slice() {
            [(1, shown)] => assert_eq!(shown.rows.len(), 1),
            other => panic!("the update's read-back was expected: {other:?}"),
        },
        other => panic!("the draft was expected to apply: {other:?}"),
    }
    assert_eq!(name_of(4), (0, None));
    assert_eq!(name_of(5), (1, Some("five".into())));

    // A document changed since its manifest was taken stops the draft
    // before anything is written: the delete ahead of it is not sent.
    ran(&format!(
        "{collection}.insertMany([{{_id: 6, name: 'f'}}, {{_id: 7, name: 'g'}}])"
    ));
    let draft = mql::draft_batch(&[delete(6)], &[update(7, "seven")], &[]).unwrap();
    let drifting = steps(&draft, vec![manifest(6), manifest(7)]);
    ran(&format!(
        "{collection}.updateOne({{_id: 7}}, {{$set: {{name: 'someone else'}}}})"
    ));
    assert_eq!(
        connection.apply_verified(&drifting, &cancel),
        ApplyOutcome::Drifted(vec![(1, Drift::Changed)])
    );
    assert_eq!(name_of(6), (1, Some("f".into())), "the delete was not sent");
    assert_eq!(name_of(7), (1, Some("someone else".into())));
    // One that is gone is told from one that changed.
    ran(&format!("{collection}.deleteOne({{_id: 7}})"));
    assert_eq!(
        connection.apply_verified(&drifting, &cancel),
        ApplyOutcome::Drifted(vec![(1, Drift::Gone)])
    );
    assert_eq!(name_of(6), (1, Some("f".into())));
}
