//! The frames a call is made of: newline-delimited JSON, one object per line,
//! at most [`call_limit`] bytes, or [`reply_limit`] for the answer. A
//! connection opens with one [`Hello`] and is answered with one `Reply` line.

use std::io::{self, BufRead, Read};

use serde::{Deserialize, Serialize};

use super::{
    CallArgs,
    tools::{MAX_DASHBOARD_INSPECTION, MAX_DASHBOARD_SOURCE, Tool, dashboard_payload},
};

/// The version the first frame must carry. A frame from another one is
/// refused rather than read as if it meant what this build's frames mean.
// Version 7 chat shims omit the origin of schema and workspace calls,
// making them indistinguishable from standalone requests after revocation.
pub(super) const PROTOCOL_VERSION: u32 = 8;

// ponytail: a first frame is a tool name, a profile name and now an agent's
// statement, so 64 KiB is beyond any statement worth reading back as rows; the
// cap is what stops a connection from making the app buffer without end.
pub(super) const FRAME_LIMIT: u64 = 64 * 1024;

pub(super) fn call_limit(tool: Tool, args: &CallArgs) -> u64 {
    if tool.has_dashboard_layout() {
        FRAME_LIMIT + dashboard_payload(args.layout.as_deref()) as u64
    } else {
        FRAME_LIMIT
    }
}

// ponytail: an answer is the app's text under `RESULT_BUDGET`, and JSON writes
// each `"` and `\` as two bytes, so the worst case is twice the text plus the
// frame's own keys; the assert below is what keeps the two numbers honest.
pub(super) const REPLY_LIMIT: u64 = 256 * 1024;

const _: () = assert!(2 * super::result::RESULT_BUDGET as u64 + 4096 <= REPLY_LIMIT);

pub(super) fn reply_limit(tool: Tool) -> u64 {
    // Only inspection embeds JSON source and metadata inside an answer.
    // The socket quotes that JSON string a second time.
    if tool == Tool::InspectDashboard {
        2 * MAX_DASHBOARD_INSPECTION as u64 + 4096
    } else {
        REPLY_LIMIT
    }
}

pub(super) fn session_key(tag: &str) -> bool {
    tag.len() == 32 && tag.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The first frame of a connection.
#[allow(
    clippy::large_enum_variant,
    reason = "decoded once per socket connection and destructured immediately"
)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Hello {
    Call {
        v: u32,
        tool: Tool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        connection: Option<String>,
        #[serde(default)]
        args: CallArgs,
    },
    /// An agent is attached. Asks nothing, and ends when the connection does.
    Presence { v: u32 },
}

/// One frame as a line ending in `\n`.
pub(super) fn encode<T: Serialize>(frame: &T) -> String {
    let mut line = serde_json::to_string(frame)
        .expect("a frame of strings, numbers and unit enums always serializes");
    line.push('\n');
    line
}

/// The next frame, without its newline. `None` is a reader with nothing left;
/// an oversized line, one cut short by the end of the stream, or one
/// that is not UTF-8 is an error.
pub(super) fn read_frame(reader: &mut impl BufRead) -> io::Result<Option<String>> {
    let mut line = Vec::new();
    let mut limit = FRAME_LIMIT;
    let mut read = reader.by_ref().take(limit).read_until(b'\n', &mut line)?;
    if read == 0 {
        return Ok(None);
    }
    // Only the shim's canonical dashboard header can extend a first frame.
    // Bound the initial read even for a client that never sends a newline.
    // decode_hello checks the actual layout allowance after JSON decoding.
    if read as u64 == limit && !line.ends_with(b"\n") {
        let layout = [Tool::RenderDashboard, Tool::UpdateDashboard]
            .into_iter()
            .any(|tool| {
                let header = format!(
                    r#"{{"kind":"call","v":{PROTOCOL_VERSION},"tool":"{}","#,
                    tool.name()
                );
                line.starts_with(header.as_bytes())
            });
        if layout {
            let extra = 6 * MAX_DASHBOARD_SOURCE as u64;
            limit += extra;
            read += reader.by_ref().take(extra).read_until(b'\n', &mut line)?;
        }
    }
    if line.last() != Some(&b'\n') {
        let reason = if read as u64 >= limit {
            "a frame ran past its size limit without ending"
        } else {
            "a frame ended before its newline"
        };
        return Err(io::Error::new(io::ErrorKind::InvalidData, reason));
    }
    line.pop();
    if line.last() == Some(&b'\r') {
        line.pop();
    }
    String::from_utf8(line)
        .map(Some)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "a frame was not UTF-8"))
}

/// Whether `line` is a JSON frame that says it is a call, whatever else it
/// holds: one [`decode_hello`] refused came from a shim of another build, a
/// version or a tool apart, which is waiting for an answer.
pub(super) fn is_a_call(line: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(line)
        .ok()
        .is_some_and(|frame| frame.get("kind").and_then(|kind| kind.as_str()) == Some("call"))
}

/// Read a first frame, refusing an unknown field, kind or tool and any
/// version but [`PROTOCOL_VERSION`].
pub(super) fn decode_hello(line: &str) -> Result<Hello, String> {
    let hello: Hello = serde_json::from_str(line)
        .map_err(|error| format!("The first frame was refused: {error}."))?;
    let (Hello::Call { v, .. } | Hello::Presence { v }) = &hello;
    if *v != PROTOCOL_VERSION {
        return Err(format!(
            "The first frame speaks version {v}; this build speaks version {PROTOCOL_VERSION}."
        ));
    }
    if let Hello::Call {
        tool,
        connection,
        args,
        ..
    } = &hello
    {
        if line.len() as u64 >= call_limit(*tool, args) {
            return Err("The tool call exceeds the frame size limit.".into());
        }
        let chat = args.chat_session.as_deref();
        let mcp = args.mcp_session.as_deref();
        if (chat.is_some() && mcp.is_some())
            || chat.or(mcp).is_some_and(|key| !session_key(key))
            || (mcp.is_some()
                && !tool.is_dashboard()
                && *tool != Tool::OpenFiles
                && !(*tool == Tool::ExecuteSql && args.preview == Some(true)))
        {
            return Err("Invalid agent session.".into());
        }
        if tool.is_dashboard() || args.preview_rows.is_some() {
            if chat.or(mcp).is_none() {
                return Err("A dashboard tool requires a session.".into());
            }
            // Apply the public schema at the socket boundary as well. The
            // private tags and client name never form part of that schema.
            let mut fields = serde_json::to_value(args).map_err(|e| e.to_string())?;
            let public = fields.as_object_mut().ok_or("Invalid tool arguments.")?;
            for key in ["chat_session", "mcp_session", "client"] {
                public.remove(key);
            }
            if let Some(name) = connection {
                public.insert("connection".into(), serde_json::Value::String(name.clone()));
            }
            tool.check(public)?;
        }
    }
    Ok(hello)
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;
    use crate::agent::{Reply, Status, tests::frame};

    #[test]
    fn dashboard_row_requests_need_a_bounded_preview_and_a_session() {
        for (limit, preview, session, ok) in [
            (0, true, true, false),
            (1, true, true, true),
            (2001, true, true, true),
            (100_000, true, true, true),
            (100_001, true, true, false),
            (5000, false, true, false),
            (5000, true, false, false),
        ] {
            let hello = Hello::Call {
                v: PROTOCOL_VERSION,
                tool: Tool::ExecuteSql,
                connection: Some("db".into()),
                args: CallArgs {
                    sql: Some("SELECT 1".into()),
                    preview: Some(preview),
                    preview_rows: Some(limit),
                    chat_session: session.then(|| "a".repeat(32)),
                    ..Default::default()
                },
            };
            assert_eq!(
                decode_hello(encode(&hello).trim_end()).is_ok(),
                ok,
                "{hello:?}"
            );
        }
    }

    #[test]
    fn a_call_frame_and_an_answer_read_back_as_written() {
        let hello = Hello::Call {
            v: PROTOCOL_VERSION,
            tool: Tool::ExecuteSql,
            connection: Some("Orders".to_string()),
            args: CallArgs {
                sql: Some("SELECT 1".to_string()),
                ..CallArgs::default()
            },
        };
        let line = encode(&hello);
        assert!(line.ends_with('\n'));
        assert_eq!(line.matches('\n').count(), 1);
        let mut reader = Cursor::new(line.into_bytes());
        let frame = read_frame(&mut reader)
            .expect("the frame reads")
            .expect("there is a frame");
        assert_eq!(decode_hello(&frame), Ok(hello));

        let reply = Reply {
            status: Status::Executed,
            text: "[]".to_string(),
        };
        let line = encode(&reply);
        assert_eq!(
            serde_json::from_str::<Reply>(line.trim_end()).expect("the answer decodes"),
            reply
        );

        let codes: Vec<String> = [
            Status::Executed,
            Status::Rejected,
            Status::RefusedByGate,
            Status::RefusedByPolicy,
            Status::Cancelled,
            Status::Expired,
            Status::AppNotRunning,
            Status::NoAnswer,
            Status::Failed,
        ]
        .map(|status| serde_json::to_string(&status).expect("a status serializes"))
        .into();
        assert_eq!(
            codes,
            [
                "\"executed\"",
                "\"rejected\"",
                "\"refused_by_gate\"",
                "\"refused_by_policy\"",
                "\"cancelled\"",
                "\"expired\"",
                "\"app_not_running\"",
                "\"no_answer\"",
                "\"failed\""
            ]
        );
    }

    #[test]
    fn a_frame_with_an_unknown_field_or_another_version_is_refused() {
        let call = |fields: &str| frame(&format!(r#""kind":"call",{fields}"#));
        for text in [
            call(r#""tool":"list_connections","extra":1"#),
            r#"{"v":1,"kind":"call","tool":"list_connections"}"#.to_string(),
            r#"{"v":2,"kind":"call","tool":"list_connections"}"#.to_string(),
            r#"{"v":4,"kind":"call","tool":"list_connections"}"#.to_string(),
            r#"{"v":5,"kind":"call","tool":"list_connections"}"#.to_string(),
            r#"{"v":6,"kind":"call","tool":"list_connections"}"#.to_string(),
            r#"{"v":7,"kind":"call","tool":"list_connections"}"#.to_string(),
            r#"{"v":9,"kind":"call","tool":"list_connections"}"#.to_string(),
            call(r#""tool":"execute_sql","args":{"sql":"SELECT 1","limit":1}"#),
            frame(r#""kind":"shout","tool":"list_connections""#),
            call(r#""tool":"drop_everything""#),
            String::new(),
            "not json".to_string(),
        ] {
            assert!(decode_hello(&text).is_err(), "{text:?} was accepted");
        }
        assert!(decode_hello(&call(r#""tool":"list_connections""#)).is_ok());
        assert!(decode_hello(&frame(r#""kind":"presence""#)).is_ok());
        assert!(decode_hello(r#"{"v":3,"kind":"presence"}"#).is_err());
        assert!(decode_hello(r#"{"v":7,"kind":"presence"}"#).is_err());
        assert!(decode_hello(r#"{"v":9,"kind":"presence"}"#).is_err());
        assert_eq!(
            decode_hello(&call(
                r#""tool":"execute_sql","connection":"Orders","args":{"sql":"SELECT 1"}"#
            )),
            Ok(Hello::Call {
                v: PROTOCOL_VERSION,
                tool: Tool::ExecuteSql,
                connection: Some("Orders".to_string()),
                args: CallArgs {
                    sql: Some("SELECT 1".to_string()),
                    ..CallArgs::default()
                },
            })
        );

        let mut long = Cursor::new(vec![b'a'; FRAME_LIMIT as usize + 10]);
        let error = read_frame(&mut long).expect_err("a frame with no end is refused");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        let mut empty = Cursor::new(Vec::new());
        assert!(matches!(read_frame(&mut empty), Ok(None)));
    }

    #[test]
    fn an_escaped_dashboard_extends_only_the_layout_budget() {
        let body = "\u{1}".repeat(MAX_DASHBOARD_SOURCE);
        let frame = |tool, connection| Hello::Call {
            v: PROTOCOL_VERSION,
            tool,
            connection: Some(connection),
            args: CallArgs {
                layout: Some(body.clone()),
                result_ids: Some(vec!["receipt".into()]),
                mcp_session: Some("d".repeat(32)),
                dashboard_id: (tool == Tool::UpdateDashboard).then(|| "tab".into()),
                revision: (tool == Tool::UpdateDashboard).then(|| "revision".into()),
                ..Default::default()
            },
        };
        for tool in [Tool::RenderDashboard, Tool::UpdateDashboard] {
            let dashboard = frame(tool, "Orders".into());
            let encoded = encode(&dashboard);
            let line = read_frame(&mut Cursor::new(encoded.as_bytes()))
                .unwrap()
                .unwrap();
            assert_eq!(decode_hello(&line), Ok(dashboard));
            let oversized = frame(tool, "x".repeat(FRAME_LIMIT as usize));
            assert!(decode_hello(encode(&oversized).trim_end()).is_err());
        }
        let mut other = Cursor::new(encode(&frame(Tool::ExecuteSql, "Orders".into())));
        assert!(read_frame(&mut other).is_err());
        assert_eq!(other.position(), FRAME_LIMIT);
    }

    #[test]
    fn the_wire_rejects_mixed_or_unscoped_sessions_and_missing_revisions() {
        let call = |tool, args| {
            decode_hello(
                encode(&Hello::Call {
                    v: PROTOCOL_VERSION,
                    connection: Some("Orders".into()),
                    tool,
                    args,
                })
                .trim_end(),
            )
        };
        let mut args = CallArgs {
            mcp_session: Some("a".repeat(32)),
            sql: Some("select 1".into()),
            ..Default::default()
        };
        assert!(call(Tool::ExecuteSql, args.clone()).is_err());
        args.preview = Some(true);
        assert!(call(Tool::ExecuteSql, args.clone()).is_ok());
        args.chat_session = Some("b".repeat(32));
        assert!(call(Tool::ExecuteSql, args).is_err());
        let mut args = CallArgs {
            layout: Some("{}".into()),
            dashboard_id: Some("tab".into()),
            ..Default::default()
        };
        assert!(call(Tool::UpdateDashboard, args.clone()).is_err());
        args.mcp_session = Some("a".repeat(32));
        assert!(call(Tool::UpdateDashboard, args.clone()).is_err());
        args.revision = Some("r".into());
        assert!(call(Tool::UpdateDashboard, args.clone()).is_ok());
        args.mcp_session = Some("bad".into());
        assert!(call(Tool::UpdateDashboard, args).is_err());
    }

    #[test]
    fn the_largest_reply_fits_the_reply_limit() {
        let text: String = (0..crate::agent::result::RESULT_BUDGET)
            .map(|at| if at % 2 == 0 { '"' } else { '\\' })
            .collect();
        let line = encode(&Reply {
            status: Status::Executed,
            text,
        });
        assert!(line.len() as u64 <= REPLY_LIMIT, "{}", line.len());
    }
}
