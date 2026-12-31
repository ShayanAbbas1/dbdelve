//! Offline Statement Execution API. Only synthetic credentials reach loopback.
use super::*;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};

pub(crate) struct Warehouse {
    port: u16,
    pub cancel: CancelToken,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Warehouse {
    pub fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let cancel = CancelToken::default();
        let pending = cancel.clone();
        let thread = std::thread::spawn(move || {
            let mut cancelled = false;
            let mut name = "Ada";
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let Some(body) = answer(&mut stream, &pending, &mut cancelled, &mut name) else {
                    break;
                };
                let text = body.to_string();
                write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",text.len()).unwrap();
            }
        });
        Self {
            port,
            cancel,
            thread: Some(thread),
        }
    }

    pub fn host(&self) -> String {
        format!("warehouse-{}.invalid", self.port)
    }
}

impl Drop for Warehouse {
    fn drop(&mut self) {
        // An empty connection wakes accept even if a client assertion failed.
        drop(TcpStream::connect(("127.0.0.1", self.port)));
        if let Some(thread) = self.thread.take() {
            let result = thread.join();
            if !std::thread::panicking() {
                result.unwrap();
            }
        }
    }
}

pub(in crate::db) fn port(config: &DatabricksConfig) -> Option<u16> {
    if config.token != "synthetic-token" {
        return None;
    }
    config
        .host
        .strip_prefix("warehouse-")?
        .strip_suffix(".invalid")?
        .parse()
        .ok()
}

fn result(names: &[&str], rows: Value) -> Value {
    let columns: Vec<_> = names
        .iter()
        .map(|name| json!({"name":name,"type_text":"STRING"}))
        .collect();
    json!({"statement_id":"done","status":{"state":"SUCCEEDED"},
        "manifest":{"total_row_count":rows.as_array().unwrap().len(),"schema":{"column_count":columns.len(),"columns":columns}},
        "result":{"chunk_index":0,"row_offset":0,"data_array":rows}})
}

fn answer(
    stream: &mut TcpStream,
    pending: &CancelToken,
    cancelled: &mut bool,
    name: &mut &'static str,
) -> Option<Value> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    if reader.read_line(&mut line).unwrap() == 0 {
        return None;
    }
    let mut len = 0;
    let mut authorized = false;
    for header in reader.by_ref().lines() {
        let header = header.unwrap();
        if header.is_empty() {
            break;
        }
        let (name, value) = header.split_once(':').unwrap();
        if name.eq_ignore_ascii_case("authorization") {
            authorized = value.trim() == "Bearer synthetic-token"
        }
        if name.eq_ignore_ascii_case("content-length") {
            len = value.trim().parse().unwrap()
        }
    }
    assert!(authorized);
    let mut bytes = vec![0; len];
    reader.read_exact(&mut bytes).unwrap();
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap();
    let path = parts
        .next()
        .unwrap()
        .strip_prefix("/api/2.0/sql/statements")
        .unwrap();
    match (method, path) {
        ("POST", "/lost/cancel" | "/unknown/cancel") => {
            pending.ask();
            Some(json!({}))
        }
        ("POST", "/update/cancel" | "/read/cancel") => {
            assert!(pending.is_asked());
            *cancelled = true;
            Some(json!({}))
        }
        ("GET", "/read") => {
            assert!(*cancelled);
            Some(json!({"statement_id":"read","status":{"state":"CANCELED"}}))
        }
        ("GET", "/update") => {
            assert!(*cancelled);
            let mut reply = result(&["num_affected_rows"], json!([["1"]]));
            reply["statement_id"] = json!("update");
            Some(reply)
        }
        ("GET", "/page") => {
            let mut reply = result(&["id", "name"], json!([["1", *name]]));
            reply["statement_id"] = json!("page");
            reply["manifest"]["schema"]["columns"][0]["type_text"] = json!("BIGINT");
            reply["manifest"]["total_row_count"] = json!(2);
            reply["result"]["next_chunk_index"] = json!(1);
            Some(reply)
        }
        ("GET", "/page/result/chunks/1") => {
            Some(json!({"chunk_index":1,"row_offset":1,"data_array":[["2",null]]}))
        }
        ("POST", "") => {
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["warehouse_id"], "0123456789abcdef");
            assert_eq!(body["catalog"], "main");
            assert_eq!(body["wait_timeout"], "0s");
            let sql = body["statement"].as_str().unwrap();
            Some(match sql {
                "SELECT 1" => result(&["1"], json!([["1"]])),
                r"INSERT INTO `main`.`people` (`id`, `name`) VALUES ('3', 'O\u0027Neil\\a'),
('4', NULL)" => {
                    assert!(body.get("schema").is_none());
                    result(&["num_affected_rows"], json!([["2"]]))
                }
                "INSERT INTO `main`.`people` (`id`, `name`) VALUES ('5', 'lost')" => {
                    json!({"statement_id":"unknown","status":{}})
                }
                _ if sql.contains("information_schema.column_masks") => {
                    assert!(sql.contains("information_schema.row_filters"));
                    assert_eq!(body["parameters"][0]["value"], "main");
                    assert_eq!(body["parameters"][1]["value"], "people");
                    result(
                        &[
                            "column_name",
                            "full_data_type",
                            "is_generated",
                            "is_identity",
                        ],
                        json!([["id", "BIGINT", "NO", "NO"], ["name", "STRING", "NO", "NO"]]),
                    )
                }
                "UPDATE `main`.`people` SET `name` = 'Grace' WHERE `id` = '1' AND `name` = 'Ada' AND (SELECT COUNT(*) FROM `main`.`people` WHERE `id` = '1' AND `name` = 'Ada') = 1" =>
                {
                    assert!(body.get("schema").is_none());
                    let count = if *name == "Ada" { "1" } else { "0" };
                    *name = "Grace";
                    result(&["num_affected_rows"], json!([[count]]))
                }
                _ if sql.starts_with("DELETE FROM") => {
                    if sql.contains("'lost'") {
                        json!({"statement_id":"unknown","status":{}})
                    } else if sql.contains("'missing'") {
                        result(&["another_count"], json!([["1"]]))
                    } else {
                        result(&["num_affected_rows"], json!([["0"]]))
                    }
                }
                _ if sql.starts_with("UPDATE") && sql.contains("people") => {
                    panic!("unexpected update {sql}")
                }
                _ if sql.starts_with("INSERT") => panic!("unexpected import {sql}"),
                _ if sql.contains(":schema_0") => {
                    assert!(sql.contains("table_catalog = current_catalog()"));
                    assert!(sql.contains("IN (:schema_0"));
                    assert!(!sql.contains("other'"));
                    assert_eq!(
                        body["parameters"][0],
                        json!({"name":"schema_0","value":"main"})
                    );
                    if sql.contains("referential_constraints") {
                        assert!(sql.contains("position_in_unique_constraint"));
                        result(
                            &[
                                "table_schema",
                                "table_name",
                                "constraint_name",
                                "column_name",
                                "referenced_schema",
                                "referenced_table",
                                "referenced_column",
                            ],
                            json!([
                                [
                                    "main",
                                    "orders",
                                    "buyer",
                                    "person_id",
                                    "main",
                                    "people",
                                    "id"
                                ],
                                [
                                    "main", "orders", "buyer", "region", "main", "people", "region"
                                ]
                            ]),
                        )
                    } else if sql.contains("table_constraints") {
                        result(
                            &[
                                "table_schema",
                                "table_name",
                                "constraint_name",
                                "column_name",
                                "key_kind",
                            ],
                            json!([
                                ["main", "people", "pk", "region", "primary"],
                                ["main", "people", "pk", "id", "primary"]
                            ]),
                        )
                    } else {
                        assert!(sql.contains("MATERIALIZED_VIEW"));
                        result(
                            &[
                                "table_schema",
                                "table_name",
                                "column_name",
                                "data_type",
                                "nullable",
                            ],
                            json!([
                                ["main", "orders", "region", "STRING", "no"],
                                ["main", "orders", "person_id", "BIGINT", "yes"],
                                ["main", "people", "region", "STRING", "no"],
                                ["main", "people", "id", "BIGINT", "no"],
                                ["main", "people", "name", "STRING", "yes"]
                            ]),
                        )
                    }
                }
                _ if sql.contains("information_schema.schemata") => {
                    assert!(sql.contains("s.catalog_name = current_catalog()"));
                    assert!(sql.contains("t.table_catalog = s.catalog_name"));
                    result(
                        &[
                            "schema_name",
                            "relation_name",
                            "relation_kind",
                            "relation_comment",
                        ],
                        json!([
                            ["empty", null, "table", null],
                            ["main", "people", "table", "Who works here"],
                            ["main", "roster", "view", null]
                        ]),
                    )
                }
                "DESCRIBE TABLE EXTENDED IDENTIFIER(:table_name) AS JSON" => {
                    assert!(body.get("schema").is_none());
                    match body["parameters"][0]["value"].as_str().unwrap() {
                        "`main`.`events`" => {
                            let description = json!({"columns":[
                                {"name":"label","default":"'welcome'"},
                                {"name":"id","default":null}
                            ]});
                            result(&["json"], json!([[description.to_string()]]))
                        }
                        "`main`.`people`" => {
                            json!({"statement_id":"older","status":{"state":"FAILED"}})
                        }
                        other => panic!("unexpected table {other}"),
                    }
                }
                _ if sql.contains("information_schema.columns") && sql.contains(":table_name") => {
                    assert!(sql.contains("table_catalog = current_catalog()"));
                    if body["parameters"][1]["value"] == "events" {
                        return Some(result(
                            &[
                                "column_name",
                                "full_data_type",
                                "is_nullable",
                                "column_default",
                                "comment",
                            ],
                            json!([
                                ["id", "BIGINT", "NO", null, null],
                                ["label", "STRING", "NO", null, null]
                            ]),
                        ));
                    }
                    assert_eq!(
                        body["parameters"],
                        json!([{"name":"schema_name","value":"main"},{"name":"table_name","value":"people"}])
                    );
                    result(
                        &[
                            "column_name",
                            "full_data_type",
                            "is_nullable",
                            "column_default",
                            "comment",
                        ],
                        json!([
                            ["id", "BIGINT", "NO", null, null],
                            ["name", "STRING", "YES", null, "display name"]
                        ]),
                    )
                }
                "SELECT current_schema()" => result(&["schema"], json!([[body["schema"]]])),
                "SELECT count(*) FROM information_schema.columns" => {
                    pending.ask();
                    json!({"statement_id":"read","status":{"state":"RUNNING"}})
                }
                "UPDATE t SET n = 2" => {
                    pending.ask();
                    json!({"statement_id":"update","status":{"state":"PENDING"}})
                }
                "SELECT * FROM missing_id"
                | "UPDATE missing_id SET n = 2 WHERE id = 1"
                | "UPDATE missing_id SET n = 2" => json!({}),
                "UPDATE missing_status SET n = 2" => json!({"statement_id":"lost","status":{}}),
                _ if sql.contains("people") => {
                    json!({"statement_id":"page","status":{"state":"PENDING"}})
                }
                _ => panic!("unexpected warehouse query {sql}"),
            })
        }
        _ => panic!("unexpected request {line}"),
    }
}
