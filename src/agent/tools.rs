//! The agent's tool list. Static: it never varies with what is visible or what
//! state the app is in, because a list that changed under the agent would be a
//! tool the agent had approved turning into another. Only results vary.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

/// A tool the agent can call, spelled on the wire as its MCP name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Tool {
    ListConnections,
    /// Finds schemas, relations and routines by name across a connection's
    /// whole catalog.
    SearchSchema,
    /// Lists a connection's databases on the server and marks the current one.
    ListDatabases,
    /// Lists a connection's schemas from its catalog.
    ListSchemas,
    /// Lists one schema's relations from the connection's catalog.
    ListTables,
    /// Describes one relation the catalog holds: columns, keys and indexes.
    DescribeTable,
    /// Returns the CREATE statement (DDL) for one table or view.
    ShowDdl,
    /// Lists one schema's foreign keys, every relation's at once.
    ListRelationships,
    /// Lists incoming foreign keys pointing at one table across schemas.
    ListReferences,
    /// Lists one schema's functions and procedures by signature.
    ListRoutines,
    /// Gives the definition of every routine of one name in one schema.
    DescribeRoutine,
    /// Runs one statement: a read at once, anything else once the user has
    /// approved it in the window.
    ExecuteSql,
    /// Asks the database for the plan of one statement, without running it
    /// unless asked to measure it.
    ExplainQuery,
    /// Inspects the workspace's active visible connection, open tabs summary
    /// and projects containing visible connections.
    GetWorkspaceState,
    /// Lists the open tabs of one visible connection (metadata only).
    ListTabs,
    /// Reads the SQL text and status of one query tab of a visible connection.
    ReadQueryTab,
    /// Switches the front connection in the DBDelve window to a visible one.
    SwitchConnection,
    /// Opens a new untitled query tab on a visible connection, optionally
    /// prefilled with SQL and/or bound to a database and schema.
    OpenQueryTab,
    /// Opens a table or view tab (data preview or structure) on a visible
    /// connection.
    OpenTable,
    /// Opens a schema's ER diagram tab on a visible connection.
    OpenDiagram,
    /// Brings an open tab of a visible connection to the front.
    ActivateTab,
    /// Closes a clean tab of a visible connection; refuses unsaved or busy tabs.
    CloseTab,
    /// Switches a visible connection's active database (and withdraws agent
    /// visibility until the user re-enables it).
    SwitchDatabase,
    /// Refreshes the schema catalog (or reconnects) a visible connection.
    RefreshConnection,
    /// Moves a visible connection into a named project (creating it if needed)
    /// or removes it from its project.
    MoveConnectionToProject,
    /// Disconnects a visible connection cleanly; refuses if edits, import or
    /// export are active.
    DisconnectConnection,
}

impl Tool {
    /// Every tool, in the order the agent is shown them.
    pub(crate) const ALL: [Tool; 26] = [
        Tool::ListConnections,
        Tool::SearchSchema,
        Tool::ListDatabases,
        Tool::ListSchemas,
        Tool::ListTables,
        Tool::DescribeTable,
        Tool::ShowDdl,
        Tool::ListRelationships,
        Tool::ListReferences,
        Tool::ListRoutines,
        Tool::DescribeRoutine,
        Tool::ExecuteSql,
        Tool::ExplainQuery,
        Tool::GetWorkspaceState,
        Tool::ListTabs,
        Tool::ReadQueryTab,
        Tool::SwitchConnection,
        Tool::OpenQueryTab,
        Tool::OpenTable,
        Tool::OpenDiagram,
        Tool::ActivateTab,
        Tool::CloseTab,
        Tool::SwitchDatabase,
        Tool::RefreshConnection,
        Tool::MoveConnectionToProject,
        Tool::DisconnectConnection,
    ];

    /// The name the agent calls it by: the spelling serde writes for it.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Tool::ListConnections => "list_connections",
            Tool::SearchSchema => "search_schema",
            Tool::ListDatabases => "list_databases",
            Tool::ListSchemas => "list_schemas",
            Tool::ListTables => "list_tables",
            Tool::DescribeTable => "describe_table",
            Tool::ShowDdl => "show_ddl",
            Tool::ListRelationships => "list_relationships",
            Tool::ListReferences => "list_references",
            Tool::ListRoutines => "list_routines",
            Tool::DescribeRoutine => "describe_routine",
            Tool::ExecuteSql => "execute_sql",
            Tool::ExplainQuery => "explain_query",
            Tool::GetWorkspaceState => "get_workspace_state",
            Tool::ListTabs => "list_tabs",
            Tool::ReadQueryTab => "read_query_tab",
            Tool::SwitchConnection => "switch_connection",
            Tool::OpenQueryTab => "open_query_tab",
            Tool::OpenTable => "open_table",
            Tool::OpenDiagram => "open_diagram",
            Tool::ActivateTab => "activate_tab",
            Tool::CloseTab => "close_tab",
            Tool::SwitchDatabase => "switch_database",
            Tool::RefreshConnection => "refresh_connection",
            Tool::MoveConnectionToProject => "move_connection_to_project",
            Tool::DisconnectConnection => "disconnect_connection",
        }
    }

    pub(crate) fn from_name(name: &str) -> Option<Tool> {
        Tool::ALL.into_iter().find(|tool| tool.name() == name)
    }

    pub(crate) fn description(self) -> &'static str {
        match self {
            Tool::ListConnections => {
                "Lists the DBDelve connections the user has made visible to agents, by name and engine."
            }
            Tool::SearchSchema => {
                "Finds schemas, tables, views, functions and procedures of a named connection whose names match `query`, best match first. The match is fuzzy: the query's characters in order, not necessarily together. Column names are not searched; describe_table gives a relation's columns."
            }
            Tool::ListDatabases => {
                "Lists the databases on the server of a named connection and marks which database the connection is currently on."
            }
            Tool::ListSchemas => "Lists the schemas of a named connection, in name order.",
            Tool::ListTables => {
                "Lists the tables and views of one schema of a named connection, with each one's kind, its parent when it is a partition, its estimated row count and its size on disk in bytes, either null where the database keeps none."
            }
            Tool::DescribeTable => {
                "Describes one table or view of a named connection: its columns with type, nullability and default, its primary key, its foreign keys and its indexes."
            }
            Tool::ShowDdl => {
                "Returns the CREATE statement (DDL) for one table or view of a named connection, including view SQL definitions, constraints and table options."
            }
            Tool::ListRelationships => {
                "Lists the foreign keys of one schema of a named connection: for each, the table and columns that hold it and the schema, table and columns it references, columns paired by position."
            }
            Tool::ListReferences => {
                "Lists the single-column foreign keys across schemas that point at one table of a named connection: source schema, source table, source column and referenced column."
            }
            Tool::ListRoutines => {
                "Lists the functions and procedures of one schema of a named connection, with each one's kind, arguments, result type and language. Overloads are listed one per row."
            }
            Tool::DescribeRoutine => {
                "Gives the definition of a function or procedure of a named connection, by schema and name: every overload of that name, each with its arguments, result type, language and body."
            }
            Tool::ExecuteSql => {
                "Runs one statement on a named connection exactly as written; one statement per call. A read answers at once with the first rows, header first. A statement that changes data, reads a file or URL, or calls a function DBDelve does not list waits until the user approves or denies it in the DBDelve window, and the call returns when they answer. The status is one of executed, rejected, expired, refused_by_gate, refused_by_policy, failed or app_not_running; app_not_running means DBDelve is closed or its agent access is off, and the user has to open it or turn access back on before a retry can succeed. DELETE, DROP, TRUNCATE, most ALTER and more than one statement per call are refused."
            }
            Tool::ExplainQuery => {
                "Returns the plan the database would use for one statement of a named connection, findings first and then the plan tree. With `analyze` true it runs the statement to measure it, which only a read may do; without it nothing is run. A statement that needs the user's approval is not run by this tool."
            }
            Tool::GetWorkspaceState => {
                "Returns the current DBDelve workspace state scoped to agent-visible connections: the active connection (null if none or hidden), each visible connection's engine, access mode, connection state, database, project and tab count, and the projects holding visible connections."
            }
            Tool::ListTabs => {
                "Lists the open tabs (query, table/view, structure, diagram, routine, users) of a named visible connection with each tab's `tab_id`, kind, title, active state, dirty flag and binding. Does not return query buffer text; use `read_query_tab` for that."
            }
            Tool::ReadQueryTab => {
                "Reads the SQL text and status of one open query tab (`tab_id` from `list_tabs`) on a named visible connection. Waits for user approval by default."
            }
            Tool::SwitchConnection => {
                "Brings a named visible connection to the front in the DBDelve window and connects it if idle. Waits for user approval by default."
            }
            Tool::OpenQueryTab => {
                "Opens a brand-new untitled query tab on a named visible connection (optionally prefilled with `sql` and/or bound to `database` and `schema`) and brings it to the front. Never modifies an existing user buffer and never runs the SQL. Waits for user approval by default."
            }
            Tool::OpenTable => {
                "Opens a table or view tab (`schema`, `table`, optional `database`, optional `structure` boolean for Structure view instead of Data preview) on a named visible connection and brings it to the front. Waits for user approval by default."
            }
            Tool::OpenDiagram => {
                "Opens the ER diagram tab for `schema` (optional `database`, optional `table` to centre on) on a named visible connection and brings it to the front. Waits for user approval by default."
            }
            Tool::ActivateTab => {
                "Activates an already-open tab (`tab_id` from `list_tabs`) on a named visible connection and brings that connection to the front. Waits for user approval by default."
            }
            Tool::CloseTab => {
                "Closes a clean open tab (`tab_id` from `list_tabs`) on a named visible connection. Refuses if the tab has unapplied edits, unsaved file changes, or a running statement. Waits for user approval by default."
            }
            Tool::SwitchDatabase => {
                "Switches a named visible connection's active database to `database`. Refuses if a transaction, unapplied edits, import or export are active. Always waits for user approval and hides the connection from agents until the user re-enables it."
            }
            Tool::RefreshConnection => {
                "Refreshes the schema catalog of a named visible connection in the DBDelve UI, or reconnects it if idle or failed. Waits for user approval by default."
            }
            Tool::MoveConnectionToProject => {
                "Moves a named visible connection into `project` (creating the project if needed), or out of its project when `project` is omitted or empty. Waits for user approval by default."
            }
            Tool::DisconnectConnection => {
                "Disconnects a named visible connection in the DBDelve UI. Refuses if unapplied edits, an import or an export are active. Waits for user approval by default."
            }
        }
    }

    /// The JSON Schema of the arguments the tool takes. None takes more
    /// than it names, so an argument it does not know is refused up front
    /// rather than ignored.
    pub(crate) fn input_schema(self) -> Map<String, Value> {
        let mut schema = Map::new();
        schema.insert("type".to_string(), json!("object"));
        let properties = match self {
            Tool::ListConnections | Tool::GetWorkspaceState => json!({}),
            Tool::SearchSchema => {
                schema.insert("required".to_string(), json!(["connection", "query"]));
                json!({ "connection": { "type": "string" }, "query": { "type": "string" } })
            }
            Tool::ListDatabases
            | Tool::ListSchemas
            | Tool::ListTabs
            | Tool::SwitchConnection
            | Tool::RefreshConnection
            | Tool::DisconnectConnection => {
                schema.insert("required".to_string(), json!(["connection"]));
                json!({ "connection": { "type": "string" } })
            }
            Tool::ListTables | Tool::ListRelationships | Tool::ListRoutines => {
                schema.insert("required".to_string(), json!(["connection", "schema"]));
                json!({ "connection": { "type": "string" }, "schema": { "type": "string" } })
            }
            Tool::DescribeTable | Tool::ShowDdl | Tool::ListReferences => {
                schema.insert(
                    "required".to_string(),
                    json!(["connection", "schema", "table"]),
                );
                json!({
                    "connection": { "type": "string" },
                    "schema": { "type": "string" },
                    "table": { "type": "string" },
                })
            }
            Tool::DescribeRoutine => {
                schema.insert(
                    "required".to_string(),
                    json!(["connection", "schema", "routine"]),
                );
                json!({
                    "connection": { "type": "string" },
                    "schema": { "type": "string" },
                    "routine": { "type": "string" },
                })
            }
            Tool::ExecuteSql => {
                schema.insert("required".to_string(), json!(["connection", "sql"]));
                json!({ "connection": { "type": "string" }, "sql": { "type": "string" } })
            }
            Tool::ExplainQuery => {
                schema.insert("required".to_string(), json!(["connection", "sql"]));
                json!({
                    "connection": { "type": "string" },
                    "sql": { "type": "string" },
                    "analyze": { "type": "boolean" },
                })
            }
            Tool::ReadQueryTab | Tool::ActivateTab | Tool::CloseTab => {
                schema.insert("required".to_string(), json!(["connection", "tab_id"]));
                json!({
                    "connection": { "type": "string" },
                    "tab_id": { "type": "string" },
                })
            }
            Tool::OpenQueryTab => {
                schema.insert("required".to_string(), json!(["connection"]));
                json!({
                    "connection": { "type": "string" },
                    "sql": { "type": "string" },
                    "database": { "type": "string" },
                    "schema": { "type": "string" },
                })
            }
            Tool::OpenTable => {
                schema.insert(
                    "required".to_string(),
                    json!(["connection", "schema", "table"]),
                );
                json!({
                    "connection": { "type": "string" },
                    "schema": { "type": "string" },
                    "table": { "type": "string" },
                    "database": { "type": "string" },
                    "structure": { "type": "boolean" },
                })
            }
            Tool::OpenDiagram => {
                schema.insert("required".to_string(), json!(["connection", "schema"]));
                json!({
                    "connection": { "type": "string" },
                    "schema": { "type": "string" },
                    "database": { "type": "string" },
                    "table": { "type": "string" },
                })
            }
            Tool::SwitchDatabase => {
                schema.insert("required".to_string(), json!(["connection", "database"]));
                json!({
                    "connection": { "type": "string" },
                    "database": { "type": "string" },
                })
            }
            Tool::MoveConnectionToProject => {
                schema.insert("required".to_string(), json!(["connection"]));
                json!({
                    "connection": { "type": "string" },
                    "project": { "type": "string" },
                })
            }
        };
        schema.insert("properties".to_string(), properties);
        schema.insert("additionalProperties".to_string(), json!(false));
        schema
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tool_is_spelled_the_same_in_its_name_and_on_the_wire() {
        for tool in Tool::ALL {
            assert_eq!(serde_json::to_value(tool).unwrap(), json!(tool.name()));
            assert_eq!(Tool::from_name(tool.name()), Some(tool));
        }
        assert_eq!(Tool::from_name("List_Connections"), None);
    }

    #[test]
    fn execute_sql_says_a_change_waits_for_the_user() {
        let text = Tool::ExecuteSql.description();
        for word in [
            "approve",
            "DBDelve window",
            "executed",
            "rejected",
            "expired",
            "refused_by_gate",
            "app_not_running",
        ] {
            assert!(text.contains(word), "{word}: {text}");
        }
        assert!(!text.contains("is not run"), "{text}");
    }

    #[test]
    fn no_tool_takes_an_argument_it_does_not_name() {
        for tool in Tool::ALL {
            let schema = tool.input_schema();
            assert_eq!(schema["type"], "object");
            assert_eq!(schema["additionalProperties"], false);
        }
        assert_eq!(Tool::ALL.len(), 26);
        for tool in [
            Tool::ListDatabases,
            Tool::ListSchemas,
            Tool::ListTabs,
            Tool::SwitchConnection,
            Tool::RefreshConnection,
            Tool::DisconnectConnection,
        ] {
            assert_eq!(tool.input_schema()["required"], json!(["connection"]));
        }
        for tool in [Tool::DescribeTable, Tool::ShowDdl, Tool::ListReferences] {
            let schema = tool.input_schema();
            assert_eq!(schema["required"], json!(["connection", "schema", "table"]));
            assert_eq!(schema["properties"]["table"], json!({"type": "string"}));
        }
        let schema = Tool::ListTables.input_schema();
        assert_eq!(schema["required"], json!(["connection", "schema"]));
        assert_eq!(schema["properties"]["schema"], json!({"type": "string"}));
        for tool in [Tool::ListRelationships, Tool::ListRoutines] {
            assert_eq!(
                tool.input_schema()["required"],
                json!(["connection", "schema"])
            );
        }
        let schema = Tool::SearchSchema.input_schema();
        assert_eq!(schema["required"], json!(["connection", "query"]));
        let schema = Tool::DescribeRoutine.input_schema();
        assert_eq!(
            schema["required"],
            json!(["connection", "schema", "routine"])
        );
        let schema = Tool::ExecuteSql.input_schema();
        assert_eq!(schema["required"], json!(["connection", "sql"]));
        assert_eq!(
            schema["properties"]["connection"],
            json!({"type": "string"})
        );
        assert_eq!(schema["properties"]["sql"], json!({"type": "string"}));
        // The statement is the only text an agent supplies to an approval.
        let mut named: Vec<_> = schema["properties"]
            .as_object()
            .expect("the properties are an object")
            .keys()
            .map(String::as_str)
            .collect();
        named.sort_unstable();
        assert_eq!(named, ["connection", "sql"]);
        let schema = Tool::ExplainQuery.input_schema();
        assert_eq!(schema["required"], json!(["connection", "sql"]));
        assert_eq!(schema["properties"]["sql"], json!({"type": "string"}));
        assert_eq!(schema["properties"]["analyze"], json!({"type": "boolean"}));
        for tool in [Tool::ReadQueryTab, Tool::ActivateTab, Tool::CloseTab] {
            let schema = tool.input_schema();
            assert_eq!(schema["required"], json!(["connection", "tab_id"]));
            assert_eq!(schema["properties"]["tab_id"], json!({"type": "string"}));
        }
        let schema = Tool::OpenQueryTab.input_schema();
        assert_eq!(schema["required"], json!(["connection"]));
        assert_eq!(schema["properties"]["sql"], json!({"type": "string"}));
        assert_eq!(schema["properties"]["database"], json!({"type": "string"}));
        assert_eq!(schema["properties"]["schema"], json!({"type": "string"}));
        let schema = Tool::OpenTable.input_schema();
        assert_eq!(schema["required"], json!(["connection", "schema", "table"]));
        assert_eq!(schema["properties"]["database"], json!({"type": "string"}));
        assert_eq!(
            schema["properties"]["structure"],
            json!({"type": "boolean"})
        );
        let schema = Tool::OpenDiagram.input_schema();
        assert_eq!(schema["required"], json!(["connection", "schema"]));
        assert_eq!(schema["properties"]["database"], json!({"type": "string"}));
        assert_eq!(schema["properties"]["table"], json!({"type": "string"}));
        let schema = Tool::SwitchDatabase.input_schema();
        assert_eq!(schema["required"], json!(["connection", "database"]));
        let schema = Tool::MoveConnectionToProject.input_schema();
        assert_eq!(schema["required"], json!(["connection"]));
        assert_eq!(schema["properties"]["project"], json!({"type": "string"}));
    }
}
