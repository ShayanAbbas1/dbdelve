use super::{
    KEY, RELATIONS, check, column_types_of, fragment, home, mongo_types, outcome, refusal, set,
    statement_with,
};
use crate::{
    db::{Engine, Target, UpdateSpelling},
    import_rows::{Json, Value},
    redis_cmd::edit::{INTEGER, STRING},
    result_grid::{NewValue, PendingRow},
    sql,
};

fn pending(
    schema: &str,
    table: &str,
    sets: &[(&str, NewValue)],
    keys: &[(&str, &str)],
    types: &[(String, String)],
) -> PendingRow {
    PendingRow {
        schema: schema.to_owned(),
        table: table.to_owned(),
        sets: sets
            .iter()
            .map(|(column, value)| ((*column).to_owned(), value.clone()))
            .collect(),
        keys: keys
            .iter()
            .map(|(column, value)| ((*column).to_owned(), (*value).to_owned()))
            .collect(),
        types: types.to_vec(),
        held: Vec::new(),
        ..Default::default()
    }
}

#[test]
fn update_batches_per_engine() {
    let mut out = String::new();
    let record = |out: &mut String, engine: Engine, case: &str, rows: &[PendingRow], ok| {
        outcome(out, engine, case, sql::update_batch(engine, rows), ok);
    };
    for engine in Engine::ALL {
        let (schema, table) = home(engine);
        match engine {
            Engine::MongoDb => {
                let types = mongo_types();
                let a = "65f0c0ffee0000000000abcd";
                let b = "65f0c0ffee0000000000abce";
                let one = |sets: &[(&str, NewValue)], keys: &[(&str, &str)]| {
                    [pending(schema, table, sets, keys, &types)]
                };
                let name = [("Name", set("it's"))];
                record(
                    &mut out,
                    engine,
                    "one row",
                    &one(&name, &[("_id", a)]),
                    true,
                );
                record(
                    &mut out,
                    engine,
                    "two rows",
                    &[
                        pending(schema, table, &name, &[("_id", a)], &types),
                        pending(
                            schema,
                            table,
                            &[("Name", NewValue::Null)],
                            &[("_id", b)],
                            &types,
                        ),
                    ],
                    true,
                );
                record(
                    &mut out,
                    engine,
                    "several sets",
                    &one(
                        &[
                            ("Name", set("it's")),
                            ("flag", set("true")),
                            ("id", set("42")),
                            ("price", set("19.99")),
                        ],
                        &[("_id", a)],
                    ),
                    true,
                );
                record(
                    &mut out,
                    engine,
                    "typed sets",
                    &one(
                        &[
                            ("created", set("2024-01-02T03:04:05.123Z")),
                            ("big", set("9007199254740993")),
                            ("ref", set("507f1f77bcf86cd799439011")),
                            ("score", set("1.5")),
                        ],
                        &[("_id", a)],
                    ),
                    true,
                );
                record(
                    &mut out,
                    engine,
                    "nullable typed set",
                    &one(&[("maybe", set("7"))], &[("_id", a)]),
                    false,
                );
                record(
                    &mut out,
                    engine,
                    "mixed typed set",
                    &one(&[("mixed", set("42"))], &[("_id", a)]),
                    false,
                );
                record(
                    &mut out,
                    engine,
                    "integer key",
                    &one(&name, &[("id", "7")]),
                    true,
                );
                record(
                    &mut out,
                    engine,
                    "composite key",
                    &one(&name, &[("_id", a), ("flag", "true")]),
                    true,
                );
                record(
                    &mut out,
                    engine,
                    "quoted key field",
                    &one(&name, &[("we\"ird", "1")]),
                    true,
                );
                record(
                    &mut out,
                    engine,
                    "default",
                    &one(&[("Name", NewValue::Default)], &[("_id", a)]),
                    false,
                );
                record(
                    &mut out,
                    engine,
                    "invalid typed set",
                    &one(&[("id", set("abc"))], &[("_id", a)]),
                    false,
                );
                record(
                    &mut out,
                    engine,
                    "invalid typed key",
                    &one(&name, &[("_id", "xyz")]),
                    false,
                );
                record(
                    &mut out,
                    engine,
                    "empty field name",
                    &one(&[("", set("v"))], &[("_id", a)]),
                    false,
                );
                record(
                    &mut out,
                    engine,
                    "dotted field name",
                    &one(&[("a.b", set("v"))], &[("_id", a)]),
                    false,
                );
                record(
                    &mut out,
                    engine,
                    "operator field name",
                    &one(&[("$set", set("v"))], &[("_id", a)]),
                    false,
                );
                record(
                    &mut out,
                    engine,
                    "operator value",
                    &one(&[("x", set("{\"$gt\": 1}"))], &[("_id", a)]),
                    false,
                );
                record(&mut out, engine, "empty", &[], false);
                record(&mut out, engine, "keyless", &one(&name, &[]), false);
            }
            Engine::Redis => {
                let types: Vec<(String, String)> =
                    [("key", STRING), ("ttl", INTEGER), ("value", STRING)]
                        .map(|(column, tag)| (column.to_owned(), tag.to_owned()))
                        .to_vec();
                let one = |sets: &[(&str, NewValue)], keys: &[(&str, &str)]| {
                    [pending(schema, table, sets, keys, &types)]
                };
                record(
                    &mut out,
                    engine,
                    "keys grid edit",
                    &one(
                        &[
                            ("key", set("user:2 \"new\"")),
                            ("value", set("a\nb é")),
                            ("ttl", set("60")),
                        ],
                        &[("key", "user:1")],
                    ),
                    true,
                );
                record(
                    &mut out,
                    engine,
                    "persist from null",
                    &one(&[("ttl", NewValue::Null)], &[("key", "k")]),
                    true,
                );
                record(
                    &mut out,
                    engine,
                    "persist from empty",
                    &one(&[("ttl", set(""))], &[("key", "k")]),
                    true,
                );
                record(&mut out, engine, "empty", &[], false);
                record(
                    &mut out,
                    engine,
                    "keyless",
                    &one(&[("value", set("v"))], &[]),
                    false,
                );
            }
            _ => {
                let types = column_types_of(engine);
                let name = [("Name", set("it's"))];
                let one = |sets: &[(&str, NewValue)], keys: &[(&str, &str)]| {
                    [pending(schema, table, sets, keys, &types)]
                };
                record(
                    &mut out,
                    engine,
                    "one row",
                    &one(&name, &[("id", "7")]),
                    true,
                );
                record(
                    &mut out,
                    engine,
                    "two rows",
                    &[
                        pending(schema, table, &name, &[("id", "7")], &types),
                        pending(
                            schema,
                            table,
                            &[("Name", NewValue::Null)],
                            &[("id", "8")],
                            &types,
                        ),
                    ],
                    true,
                );
                record(
                    &mut out,
                    engine,
                    "composite keys",
                    &[
                        pending(schema, table, &name, &KEY, &types),
                        pending(
                            schema,
                            table,
                            &name,
                            &[("id", "8"), ("Region", "us")],
                            &types,
                        ),
                    ],
                    true,
                );
                record(
                    &mut out,
                    engine,
                    "default",
                    &one(&[("Name", NewValue::Default)], &[("id", "7")]),
                    true,
                );
                record(&mut out, engine, "empty", &[], false);
                record(&mut out, engine, "keyless", &one(&name, &[]), false);
                if engine == Engine::ClickHouse {
                    let every = |keys: &[(&str, &str)], nulls: &[&str], update| PendingRow {
                        null_keys: nulls.iter().map(|column| (*column).to_owned()).collect(),
                        update,
                        ..pending(schema, table, &name, keys, &types)
                    };
                    let (lightweight, alter) =
                        (UpdateSpelling::Update, UpdateSpelling::AlterUpdate);
                    record(
                        &mut out,
                        engine,
                        "null terms",
                        &[every(&[("id", "7")], &["Region", "flag"], lightweight)],
                        true,
                    );
                    record(
                        &mut out,
                        engine,
                        "only null terms",
                        &[every(&[], &["id", "Region"], lightweight)],
                        true,
                    );
                    record(
                        &mut out,
                        engine,
                        "alter update",
                        &[every(&KEY, &[], alter)],
                        true,
                    );
                    record(
                        &mut out,
                        engine,
                        "alter update, null terms",
                        &[every(&[("id", "7")], &["Region"], alter)],
                        true,
                    );
                    record(
                        &mut out,
                        engine,
                        "alter update, two rows",
                        &[
                            every(&[("id", "7")], &["Region"], alter),
                            every(&[("id", "8")], &[], alter),
                        ],
                        true,
                    );
                    record(
                        &mut out,
                        engine,
                        "both spellings",
                        &[
                            every(&[("id", "7")], &[], lightweight),
                            every(&[("id", "8")], &["Region"], alter),
                        ],
                        true,
                    );
                    let deleted = sql::delete_row_matching(
                        engine,
                        schema,
                        table,
                        &[("id", "7")],
                        &["Region", "flag"],
                        &types,
                    );
                    statement_with(
                        &mut out,
                        engine,
                        "delete, null terms",
                        deleted.as_deref(),
                        "",
                    );
                }
            }
        }
    }
    check("batches_update", &out);
}

fn expect_by_engine(engine: Engine, skip: bool) -> bool {
    match engine {
        // Each has `SkipDuplicates::None`: no clause to skip a row that exists.
        Engine::Snowflake
        | Engine::SqlServer
        | Engine::ClickHouse
        | Engine::Oracle
        | Engine::Generic => !skip,
        Engine::Redis => false,
        Engine::Databricks => !skip,
        _ => true,
    }
}

type Rows = Vec<Vec<Option<Value>>>;

fn import_case(
    out: &mut String,
    engine: Engine,
    case: &str,
    (schema, table): (&str, &str),
    columns: &[(&str, &str)],
    rows: &Rows,
    expect: fn(Engine, bool) -> bool,
) {
    let borrowed: Vec<Vec<Option<&Value>>> = rows
        .iter()
        .map(|row| row.iter().map(Option::as_ref).collect())
        .collect();
    for skip in [false, true] {
        let text = sql::insert_rows(engine, schema, table, columns, &borrowed, skip);
        outcome(
            out,
            engine,
            &format!("{case} · skip={skip}"),
            text,
            expect(engine, skip),
        );
    }
}

fn some(values: Vec<Value>) -> Vec<Option<Value>> {
    values.into_iter().map(Some).collect()
}

fn mongo_only_false(engine: Engine, skip: bool) -> bool {
    engine != Engine::MongoDb && expect_by_engine(engine, skip)
}

#[test]
fn import_chunks_per_engine() {
    let mut out = String::new();
    let base_columns = [
        ("id", "integer"),
        ("Name", "text"),
        ("flag", "boolean"),
        ("at", "timestamp"),
    ];
    let base_rows: Rows = vec![
        some(vec![
            Value::Number("1".into()),
            Value::Text("it's \\ é".into()),
            Value::Bool(true),
            Value::Date {
                text: "2024-01-02T03:04:05.123Z".into(),
                millis: 1_704_164_645_123,
            },
        ]),
        some(vec![
            Value::Number("-2.5".into()),
            Value::Null,
            Value::Bool(false),
            Value::Text(String::new()),
        ]),
    ];
    let json = |text: &str| Value::Json(serde_json::from_str::<Json>(text).unwrap());
    let doc_columns = [("id", "integer"), ("doc", "json")];
    let one_text = |text: &str| -> Rows { vec![some(vec![Value::Text(text.into())])] };
    let numbers: Rows = [
        "9223372036854775807",
        "9223372036854775808",
        "0.1",
        "12345678901234567890",
    ]
    .iter()
    .map(|n| some(vec![Value::Number((*n).into())]))
    .collect();
    for engine in Engine::ALL {
        let home = home(engine);
        let mut run = |case: &str,
                       relation: (&str, &str),
                       columns: &[(&str, &str)],
                       rows: &Rows,
                       expect: fn(Engine, bool) -> bool| {
            import_case(&mut out, engine, case, relation, columns, rows, expect);
        };
        run("base", home, &base_columns, &base_rows, expect_by_engine);
        run(
            "json cell",
            home,
            &doc_columns,
            &vec![some(vec![
                Value::Number("1".into()),
                json(r#"{"a":[1,"it's",null,{"b":true}],"c":"x\\\\y"}"#),
            ])],
            expect_by_engine,
        );
        run(
            "json null and scalar",
            home,
            &[("doc", "json")],
            &vec![
                some(vec![json("null")]),
                some(vec![json("\"text\"")]),
                some(vec![json("7")]),
            ],
            expect_by_engine,
        );
        run(
            "missing cell",
            home,
            &[("id", "integer"), ("Name", "text")],
            &vec![vec![Some(Value::Number("1".into())), None]],
            |engine, _| engine == Engine::MongoDb,
        );
        run("empty columns", home, &[], &vec![vec![]], |engine, _| {
            engine == Engine::MongoDb
        });
        run("empty rows", home, &base_columns, &vec![], |_, _| false);
        run(
            "big numbers",
            home,
            &[("n", "numeric")],
            &numbers,
            expect_by_engine,
        );
        if engine == Engine::MongoDb {
            run(
                "35 digit number",
                home,
                &[("n", "numeric")],
                &vec![some(vec![Value::Number("1".repeat(35))])],
                |_, _| false,
            );
        }
        for name in ["we\"ird", "back`tick", "it's", "[x]", "a.b", ""] {
            let rejected = matches!(name, "a.b" | "");
            run(
                &format!("conflict column {name}"),
                home,
                &[(name, "text")],
                &one_text("v"),
                if rejected {
                    mongo_only_false
                } else {
                    expect_by_engine
                },
            );
        }
        run(
            "operator column",
            home,
            &[("$set", "text")],
            &one_text("v"),
            mongo_only_false,
        );
        for (case, schema, relation) in RELATIONS {
            run(
                &format!("relation {case}"),
                (schema, relation),
                &base_columns,
                &base_rows,
                expect_by_engine,
            );
        }
    }
    check("batches_import", &out);
}

#[test]
fn transaction_brackets_per_engine() {
    let mut out = String::new();
    let bracket = |text: &str| format!(" bracket={}", sql::is_transaction_bracket(text));
    for engine in Engine::ALL {
        match engine.all_or_nothing() {
            Ok(text) => statement_with(
                &mut out,
                engine,
                "all_or_nothing",
                Some(text),
                &bracket(text),
            ),
            Err(message) => refusal(&mut out, engine, "all_or_nothing", message),
        }
        let start = engine.transaction_start();
        let extra = start.map(bracket).unwrap_or_default();
        statement_with(&mut out, engine, "transaction_start", start, &extra);
        for text in ["COMMIT", "ROLLBACK"] {
            statement_with(&mut out, engine, text, Some(text), &bracket(text));
        }
    }
    check("batches_brackets", &out);
}

#[test]
fn appended_statements_per_engine() {
    let mut out = String::new();
    for engine in Engine::ALL {
        let types = if engine == Engine::MongoDb {
            mongo_types()
        } else {
            column_types_of(engine)
        };
        let generated = if engine == Engine::Redis {
            "UNLINK k".to_owned()
        } else {
            sql::delete_row(engine, "public", "accounts", &[("id", "7")], &types).unwrap()
        };
        let mut buffers = vec![
            "",
            "SELECT 1",
            "SELECT 1;",
            "SELECT 1 -- note",
            "SELECT 1\n/* c */\n",
        ];
        match engine {
            Engine::MongoDb => buffers.push(r#"db.getCollection("a").find({})"#),
            Engine::Redis => buffers.push("GET k"),
            _ => {}
        }
        for buffer in buffers {
            let appended = sql::appended_statement(engine, buffer, &generated);
            fragment(
                &mut out,
                engine,
                &format!("buffer {buffer:?}"),
                Some(&appended),
            );
        }
    }
    check("batches_appended", &out);
}

/// A Row send writes its `UPDATE` through the draft's writers over one row, so
/// it is one statement wherever Row mode is offered, and the read of its row is
/// cut from the gated text: there is a read exactly where the gate admits the
/// write, and it passes the select gate. Engines are the ones whose target
/// answers `row_edits`, never a list of this test's own.
///
/// A relation whose name the gate does not read is refused as a draft's apply
/// refuses it (`dbdelve refused to run a statement it wrote itself`), and sends
/// nothing; `plain`, `reserved` and `mixed case` are admitted everywhere, which
/// keeps the loop from passing by refusing every name.
#[test]
fn a_row_sends_update_is_one_gated_statement_wherever_row_mode_is_offered() {
    let engines: Vec<_> = Engine::ALL
        .into_iter()
        .filter(|engine| Target::built_in(*engine).row_edits())
        .collect();
    assert!(engines.len() > 1, "{engines:?}");
    for engine in engines {
        let types = column_types_of(engine);
        for (case, schema, table) in RELATIONS {
            let sets = [("Name", set("it's")), ("payload", NewValue::Default)];
            let row = [pending(schema, table, &sets, &KEY, &types)];
            let at = format!("{engine:?} {case}");
            let text = sql::update_batch(engine, &row).unwrap_or_else(|why| panic!("{at}: {why}"));
            assert_eq!(
                sql::Buffer::for_engine(engine, &text).statements().len(),
                1,
                "{at}: {text}"
            );
            assert!(!sql::is_transaction_bracket(&text), "{at}: {text}");
            let admitted = sql::is_generated_write_on(engine, &text);
            let read = sql::row_read(engine, &text);
            assert_eq!(read.is_some(), admitted, "{at}: {text}");
            if let Some(read) = read {
                assert!(sql::is_generated_select(engine, &read), "{at}: {read}");
            }
            if ["plain", "reserved", "mixed case"].contains(&case) {
                assert!(admitted, "{at}: {text}");
            }
        }
    }
}

fn draft_delete(
    schema: &str,
    table: &str,
    id: &str,
    types: &[(String, String)],
) -> sql::DraftDelete {
    sql::DraftDelete {
        schema: schema.to_owned(),
        table: table.to_owned(),
        keys: vec![("id".to_owned(), id.to_owned())],
        null_keys: Vec::new(),
        types: types.to_vec(),
    }
}

fn draft_insert(
    schema: &str,
    table: &str,
    columns: &[(&str, Option<&str>)],
    types: &[(String, String)],
) -> sql::DraftInsert {
    sql::DraftInsert {
        schema: schema.to_owned(),
        table: table.to_owned(),
        columns: columns
            .iter()
            .map(|(column, value)| ((*column).to_owned(), value.map(str::to_owned)))
            .collect(),
        types: types.to_vec(),
    }
}

#[test]
fn draft_batches_per_engine() {
    let mut out = String::new();
    let (_, schema, table) = RELATIONS[0];
    for engine in Engine::ALL
        .into_iter()
        .filter(|engine| engine.syntax() == crate::db::Syntax::Sql)
    {
        let spec = engine.spec();
        let types = column_types_of(engine);
        let delete = |id| draft_delete(schema, table, id, &types);
        let update = |id| {
            pending(
                schema,
                table,
                &[("Name", set("it's"))],
                &[("id", id)],
                &types,
            )
        };
        let insert =
            |id, name| draft_insert(schema, table, &[("id", Some(id)), ("Name", name)], &types);
        let mut record = |case: &str, deletes: &[_], updates: &[_], inserts: &[_], ok| {
            outcome(
                &mut out,
                engine,
                case,
                sql::sql_draft_batch(spec, deletes, updates, inserts),
                ok,
            );
        };
        let mixed = (
            [delete("7"), delete("8")],
            [update("5"), update("6")],
            [insert("9", Some("a")), insert("10", Some("b"))],
        );
        record("mixed bracketed", &mixed.0, &mixed.1, &mixed.2, true);
        record("one delete", &[delete("7")], &[], &[], true);
        record("one update", &[], &[update("5")], &[], true);
        record("one insert", &[], &[], &[insert("9", Some("a"))], true);
        record("marks only", &mixed.0, &[], &[], true);
        record("adds only", &[], &[], &mixed.2, true);
        record(
            "an insert holding a null",
            &[],
            &[],
            &[insert("9", None)],
            true,
        );
        record("empty", &[], &[], &[], false);
    }
    check("batches_draft", &out);
}

/// A draft is written by one function and read by two checks, and the apply
/// reviews it only when both agree: the gate admits its shape, and the key check
/// finds the grid's key on the grid's table in every `DELETE`. So wherever the
/// gate admits a generated draft the key check counts its one `DELETE`, and the
/// gate recovers its three statements; `plain`, `reserved` and `mixed case` are
/// admitted everywhere, which keeps the loop from passing by refusing every
/// name. A relation the gate refuses is recorded as it is, not asserted
/// admitted, as the update test above does.
#[test]
fn every_draft_output_is_gated_wherever_row_mode_is_offered() {
    let engines: Vec<_> = Engine::ALL
        .into_iter()
        .filter(|engine| Target::built_in(*engine).row_edits())
        .collect();
    assert!(engines.len() > 1, "{engines:?}");
    for engine in engines {
        let types = column_types_of(engine);
        for (case, schema, table) in RELATIONS {
            let delete = [draft_delete(schema, table, "7", &types)];
            let update = [pending(
                schema,
                table,
                &[("Name", set("it's"))],
                &[("id", "8")],
                &types,
            )];
            let insert = [draft_insert(
                schema,
                table,
                &[("id", Some("9")), ("Name", None)],
                &types,
            )];
            let at = format!("{engine:?} {case}");
            let text = sql::draft_batch(engine, &delete, &update, &insert)
                .unwrap_or_else(|why| panic!("{at}: {why}"));
            let admitted = sql::is_generated_write_on(engine, &text);
            if admitted {
                assert_eq!(
                    sql::draft_deletes_match(engine, &text, &["id"], schema, table),
                    Some(1),
                    "{at}: {text}"
                );
                assert_eq!(
                    sql::generated_writes(engine, &text).map(|statements| statements.len()),
                    Some(3),
                    "{at}: {text}"
                );
            }
            if ["plain", "reserved", "mixed case"].contains(&case) {
                assert!(admitted, "{at}: {text}");
            }
        }
    }
}

/// The MongoDB draft's spellings: one statement per document, in the draft's
/// order, each ending `;`, and the refusals a draft that cannot be written has.
#[test]
fn mongo_draft_batches() {
    let mut out = String::new();
    let engine = Engine::MongoDb;
    let types = mongo_types();
    let id = |n: u8| format!("ObjectId('65a4f1c0ffffffffffffff{n:02x}')");
    let delete = |n: u8| sql::DraftDelete {
        keys: vec![("_id".to_owned(), id(n))],
        ..draft_delete("dbdelve_dev", "accounts", "", &types)
    };
    let update = |n: u8, name: &str| {
        pending(
            "dbdelve_dev",
            "accounts",
            &[("Name", set(name))],
            &[("_id", &id(n))],
            &types,
        )
    };
    let insert = |name: Option<&str>| {
        draft_insert(
            "dbdelve_dev",
            "accounts",
            &[("id", Some("9")), ("Name", name)],
            &types,
        )
    };
    let mut record = |case: &str, deletes: &[_], updates: &[_], inserts: &[_], ok| {
        outcome(
            &mut out,
            engine,
            case,
            crate::mql::draft_batch(deletes, updates, inserts),
            ok,
        );
    };
    record(
        "mixed",
        &[delete(1), delete(2)],
        &[update(3, "it's"), update(4, "b")],
        &[insert(Some("a")), insert(Some("b"))],
        true,
    );
    record("marks only", &[delete(1), delete(2)], &[], &[], true);
    record(
        "adds only",
        &[],
        &[],
        &[insert(Some("a")), insert(Some("b"))],
        true,
    );
    record(
        "an added document holding a null",
        &[],
        &[],
        &[insert(None)],
        true,
    );
    let mut unnamed = delete(1);
    unnamed.null_keys = vec!["_id".to_owned()];
    record("a mark with a null key", &[unnamed], &[], &[], false);
    record("empty", &[], &[], &[], false);
    check("batches_mongo_draft", &out);
}
