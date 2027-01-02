//! Offline Cloudflare D1 REST API mock. Only synthetic credentials reach loopback.

use super::D1Config;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::Duration;

pub(crate) const APP_DB_UUID: &str = "11111111-2222-3333-4444-555555555555";
pub(crate) const ANALYTICS_DB_UUID: &str = "22222222-3333-4444-5555-666666666666";

pub(crate) struct MockD1 {
    port: u16,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl MockD1 {
    pub fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let thread = std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let Some((status, body)) = answer(&mut stream) else {
                    break;
                };
                let text = body.to_string();
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                    text.len()
                )
                .unwrap();
            }
        });
        Self {
            port,
            thread: Some(thread),
        }
    }

    pub fn account_id(&self) -> String {
        format!("mock-d1-{}", self.port)
    }
}

impl Drop for MockD1 {
    fn drop(&mut self) {
        drop(TcpStream::connect(("127.0.0.1", self.port)));
        if let Some(thread) = self.thread.take() {
            let result = thread.join();
            if !std::thread::panicking() {
                result.unwrap();
            }
        }
    }
}

pub(in crate::db) fn port(config: &D1Config) -> Option<u16> {
    if config.token != "synthetic-d1-token" {
        return None;
    }
    config
        .account_id
        .trim()
        .to_ascii_lowercase()
        .strip_prefix("mock-d1-")?
        .parse()
        .ok()
}

fn raw_ok(columns: &[&str], rows: Value) -> Value {
    json!({
        "success": true,
        "errors": [],
        "messages": [],
        "result": [{
            "success": true,
            "meta": {
                "changed_db": false,
                "changes": 0,
                "duration": 0.42,
                "rows_read": rows.as_array().map_or(0, Vec::len),
                "rows_written": 0
            },
            "results": {
                "columns": columns,
                "rows": rows
            }
        }]
    })
}

fn answer(stream: &mut TcpStream) -> Option<(&'static str, Value)> {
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
        if let Some((name, value)) = header.split_once(':') {
            if name.eq_ignore_ascii_case("authorization") {
                authorized = value.trim() == "Bearer synthetic-d1-token";
            }
            if name.eq_ignore_ascii_case("content-length") {
                len = value.trim().parse().unwrap_or(0);
            }
        }
    }
    let mut bytes = vec![0; len];
    if len > 0 {
        reader.read_exact(&mut bytes).unwrap();
    }
    if !authorized {
        return Some((
            "401 Unauthorized",
            json!({
                "success": false,
                "errors": [{"code": 10000, "message": "Authentication error"}],
                "messages": [],
                "result": null
            }),
        ));
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let path = parts.next().unwrap_or_default();

    if method == "GET" && path.contains("/d1/database?") {
        return Some((
            "200 OK",
            json!({
                "success": true,
                "errors": [],
                "messages": [],
                "result": [
                    { "uuid": APP_DB_UUID, "name": "app-db", "version": "production" },
                    { "uuid": ANALYTICS_DB_UUID, "name": "analytics-db", "version": "production" }
                ],
                "result_info": {
                    "count": 2,
                    "page": 1,
                    "per_page": 100,
                    "total_count": 2
                }
            }),
        ));
    }

    if method == "POST" && path.ends_with("/raw") {
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        let sql = body["sql"].as_str().unwrap_or_default();
        let is_analytics = path.contains(ANALYTICS_DB_UUID);

        if sql == "SELECT 1" {
            return Some(("200 OK", raw_ok(&["1"], json!([[1]]))));
        }
        if is_analytics && sql == "SELECT 'analytics'" {
            return Some(("200 OK", raw_ok(&["'analytics'"], json!([["analytics"]]))));
        }
        if sql.contains("sqlite_master") && sql.contains("relation_kind") {
            return Some((
                "200 OK",
                raw_ok(
                    &["schema_name", "relation_name", "relation_kind"],
                    json!([["main", "users", "table"]]),
                ),
            ));
        }
        if sql.contains("pragma_table_xinfo('users')") {
            return Some((
                "200 OK",
                raw_ok(
                    &["column_name", "data_type", "nullable", "column_default"],
                    json!([["id", "INTEGER", "no", ""], ["email", "TEXT", "no", ""]]),
                ),
            ));
        }
        if sql.contains("pragma_index_list('users')") {
            return Some((
                "200 OK",
                raw_ok(
                    &[
                        "object_name",
                        "is_unique",
                        "origin",
                        "partial",
                        "definition",
                        "column_name",
                        "descending",
                    ],
                    json!([]),
                ),
            ));
        }
        if sql.contains("pragma_table_info('users')") {
            return Some(("200 OK", raw_ok(&["column_name"], json!([["id"]]))));
        }
        if sql.contains("pragma_foreign_key_list('users')") {
            return Some((
                "200 OK",
                raw_ok(
                    &[
                        "constraint_name",
                        "column_name",
                        "referenced_schema",
                        "referenced_table",
                        "referenced_column",
                    ],
                    json!([]),
                ),
            ));
        }
        if sql.contains("SELECT sql FROM") && sql.contains("sqlite_master") {
            return Some((
                "200 OK",
                raw_ok(
                    &["sql"],
                    json!([["CREATE TABLE users (id INTEGER PRIMARY KEY, email TEXT NOT NULL)"]]),
                ),
            ));
        }
        if sql == "SELECT id, raw_blob, note FROM sample" {
            return Some((
                "200 OK",
                raw_ok(
                    &["id", "raw_blob", "note"],
                    json!([[1, [72, 105], null], [2, [0, 255], "second"]]),
                ),
            ));
        }
        return Some(("200 OK", raw_ok(&["ok"], json!([["ok"]]))));
    }

    Some((
        "404 Not Found",
        json!({
            "success": false,
            "errors": [{"code": 7404, "message": "Database not found"}],
            "messages": [],
            "result": null
        }),
    ))
}
