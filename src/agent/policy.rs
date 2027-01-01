//! Per-tool and per-class policy for agent calls.
//!
//! Policy sits around [`crate::sql::agent_gate_on`], never inside it. It can
//! refuse a call the gate allowed or hold it for a click, and can let a
//! gate-approved write run without a click when the owner has opted in, but it
//! never turns a gate `Refuse` into anything else and never widens what a
//! connection's mode allows.

use std::{collections::BTreeMap, path::Path};

use serde::Deserialize;

use crate::sql::{AgentVerdict, Mode, Refusal};

use super::tools::Tool;

/// What DBDelve does when an agent calls a tool or statement class.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PolicyLevel {
    Deny,
    Ask,
    Auto,
}

impl PolicyLevel {
    pub(crate) fn slug(self) -> &'static str {
        match self {
            Self::Deny => "deny",
            Self::Ask => "ask",
            Self::Auto => "auto",
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Deny => crate::i18n::t("agent.policy.deny"),
            Self::Ask => crate::i18n::t("agent.policy.ask"),
            Self::Auto => crate::i18n::t("agent.policy.auto"),
        }
    }

    pub(crate) fn from_slug(slug: &str) -> Option<Self> {
        match slug {
            "deny" => Some(Self::Deny),
            "ask" => Some(Self::Ask),
            "auto" => Some(Self::Auto),
            _ => None,
        }
    }
}

/// Every row in the policy table: a kind of call, not a tool. A person decides
/// how much to trust an agent by what a call can do (read the catalog, read
/// rows, change rows, see their editor, change their window), and every tool
/// in a row does the same kind of thing, so a row per tool would ask the same
/// question many times over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub(crate) enum PolicyRow {
    /// The catalog tools, plans and tab metadata. Dashboard inspection also
    /// requires access to reads, open tabs and a per-tab Live editing grant.
    Schema = 0,
    ExecuteSqlReads = 1,
    ExecuteSqlWrites = 2,
    ExecuteSqlSensitiveReads = 3,
    /// `read_query_tab`: the text in the user's own editor.
    ReadQueryTab = 4,
    /// Open a tab or update an explicitly shared dashboard in place.
    OpenTabs = 5,
}

impl PolicyRow {
    pub(crate) const SQL_CLASSES: [Self; 3] = [
        Self::ExecuteSqlReads,
        Self::ExecuteSqlWrites,
        Self::ExecuteSqlSensitiveReads,
    ];

    pub(crate) const ALL: [Self; 6] = [
        Self::Schema,
        Self::ExecuteSqlReads,
        Self::ExecuteSqlWrites,
        Self::ExecuteSqlSensitiveReads,
        Self::ReadQueryTab,
        Self::OpenTabs,
    ];

    /// The row for a non-`execute_sql` tool, or `None` for `execute_sql`,
    /// whose class is decided from the gate's verdict.
    pub(crate) fn from_tool(tool: Tool) -> Option<Self> {
        match tool {
            Tool::ExecuteSql => None,
            Tool::ReadQueryTab => Some(Self::ReadQueryTab),
            Tool::OpenQueryTab
            | Tool::OpenTable
            | Tool::RenderDashboard
            | Tool::UpdateDashboard => Some(Self::OpenTabs),
            Tool::GetTheme
            | Tool::ListDashboards
            | Tool::InspectDashboard
            | Tool::ListConnections
            // Denied with the catalog. Otherwise always asked, whatever the
            // level: it adds to what an agent can read.
            | Tool::OpenFiles
            | Tool::ListDatabases
            | Tool::ListSchemas
            | Tool::ListTables
            | Tool::SearchSchema
            | Tool::DescribeTable
            | Tool::DescribeRoutine
            | Tool::ExplainQuery
            | Tool::ListTabs => Some(Self::Schema),
        }
    }

    pub(crate) fn slug(self) -> &'static str {
        match self {
            Self::Schema => "schema",
            Self::ExecuteSqlReads => "execute_sql_reads",
            Self::ExecuteSqlWrites => "execute_sql_writes",
            Self::ExecuteSqlSensitiveReads => "execute_sql_sensitive_reads",
            Self::ReadQueryTab => "read_query_tab",
            Self::OpenTabs => "open_tabs",
        }
    }

    pub(crate) fn from_slug(slug: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|row| row.slug() == slug)
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Schema => crate::i18n::t("agent.policy.schema_and_plans"),
            Self::ExecuteSqlReads => crate::i18n::t("agent.policy.reads"),
            Self::ExecuteSqlWrites => crate::i18n::t("agent.policy.writes"),
            Self::ExecuteSqlSensitiveReads => crate::i18n::t("agent.policy.sensitive_reads"),
            Self::ReadQueryTab => crate::i18n::t("agent.policy.read_query_tabs"),
            Self::OpenTabs => crate::i18n::t("agent.policy.open_tabs"),
        }
    }

    pub(crate) fn default_level(self) -> PolicyLevel {
        match self {
            Self::Schema | Self::ExecuteSqlReads => PolicyLevel::Auto,
            Self::ExecuteSqlWrites | Self::ReadQueryTab | Self::OpenTabs => PolicyLevel::Ask,
            Self::ExecuteSqlSensitiveReads => PolicyLevel::Deny,
        }
    }

    /// Sensitive reads offer Deny and Ask only, never Auto.
    pub(crate) fn allows(self, level: PolicyLevel) -> bool {
        self.choices().contains(&level)
    }

    pub(crate) fn choices(self) -> &'static [PolicyLevel] {
        match self {
            Self::ExecuteSqlSensitiveReads => &[PolicyLevel::Deny, PolicyLevel::Ask],
            _ => &[PolicyLevel::Deny, PolicyLevel::Ask, PolicyLevel::Auto],
        }
    }
}

/// The saved and live policy across every tool and `execute_sql` class.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AgentPolicy {
    levels: [PolicyLevel; PolicyRow::ALL.len()],
}

impl Default for AgentPolicy {
    fn default() -> Self {
        let mut levels = [PolicyLevel::Deny; PolicyRow::ALL.len()];
        for row in PolicyRow::ALL {
            levels[row as usize] = row.default_level();
        }
        Self { levels }
    }
}

impl AgentPolicy {
    pub(crate) fn get(&self, row: PolicyRow) -> PolicyLevel {
        let level = self.levels[row as usize];
        if row.allows(level) {
            level
        } else {
            row.default_level()
        }
    }

    /// Set `row` to `level` when `row` admits it; returns whether the value
    /// was accepted.
    pub(crate) fn set(&mut self, row: PolicyRow, level: PolicyLevel) -> bool {
        if !row.allows(level) {
            return false;
        }
        self.levels[row as usize] = level;
        true
    }

    /// The policy level for a non-`execute_sql` tool.
    pub(crate) fn tool_level(&self, tool: Tool) -> Option<PolicyLevel> {
        // Setting any of these to Deny revokes all live grants, including
        // access to the layout and values through the two read-only tools.
        if tool.is_live_edit()
            && (self.get(PolicyRow::Schema) == PolicyLevel::Deny
                || self.get(PolicyRow::ExecuteSqlReads) == PolicyLevel::Deny
                || self.get(PolicyRow::OpenTabs) == PolicyLevel::Deny)
        {
            return Some(PolicyLevel::Deny);
        }
        PolicyRow::from_tool(tool).map(|row| self.get(row))
    }

    /// Whether `list_tools` advertises `tool`: a schema tool set to Deny is
    /// omitted; `execute_sql` stays listed so its classes are enforced per
    /// statement.
    pub(crate) fn tool_listed(&self, tool: Tool) -> bool {
        self.tool_level(tool) != Some(PolicyLevel::Deny)
    }

    /// How many tools `list_tools` currently advertises.
    pub(crate) fn listed_tool_count(&self) -> usize {
        Tool::ALL
            .into_iter()
            .filter(|tool| self.tool_listed(*tool))
            .count()
    }

    /// Decode from `[settings.agent_policy]`. Any missing, unknown or
    /// disallowed entry falls back to that row's default, never more
    /// permissive.
    pub(crate) fn from_stored(stored: Option<&BTreeMap<String, String>>) -> Self {
        let mut policy = Self::default();
        let Some(stored) = stored else {
            return policy;
        };
        for (key, value) in stored {
            if let Some(row) = PolicyRow::from_slug(key)
                && let Some(level) = PolicyLevel::from_slug(value)
                && row.allows(level)
            {
                policy.levels[row as usize] = level;
            }
        }
        policy
    }

    /// Encode only the rows that differ from their defaults, or `None` when
    /// every row is at its default.
    pub(crate) fn to_stored(&self) -> Option<BTreeMap<String, String>> {
        let mut map = BTreeMap::new();
        for row in PolicyRow::ALL {
            let level = self.get(row);
            if level != row.default_level() {
                map.insert(row.slug().to_string(), level.slug().to_string());
            }
        }
        (!map.is_empty()).then_some(map)
    }

    /// One-line summary of the `execute_sql` classes for the mark's hover
    /// preview.
    pub(crate) fn summary(&self) -> String {
        crate::i18n::tf(
            "agent.policy.reads_writes_sensitive_reads",
            &[
                ("value1", &(self.get(PolicyRow::ExecuteSqlReads).label())),
                ("value2", &(self.get(PolicyRow::ExecuteSqlWrites).label())),
                (
                    "value3",
                    &(self.get(PolicyRow::ExecuteSqlSensitiveReads).label()),
                ),
            ],
        )
    }
}

/// What the bridge does with an `execute_sql` call once [`agent_gate_on`] has
/// judged it and [`AgentPolicy`] has been applied around that verdict.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SqlPolicyDecision {
    /// The gate itself refused the statement; policy never changes this.
    RefuseByGate(Refusal),
    /// The policy row for this statement's class is Deny.
    RefuseByPolicy(PolicyRow),
    /// The policy row for this statement's class is Ask; wait for the human.
    Ask { row: PolicyRow, is_write: bool },
    /// The gate said Run and reads are Auto.
    RunRead,
    /// The gate approved a write and writes are Auto.
    RunWrite,
}

/// Apply `policy` around `verdict` for an `execute_sql` call.
///
/// A gate `Refuse` is returned unchanged regardless of policy. Sensitive reads
/// (`Approve` with a `ReadOnly` verdict) can never return `RunRead` or
/// `RunWrite`.
pub(crate) fn resolve_sql(policy: &AgentPolicy, verdict: &AgentVerdict) -> SqlPolicyDecision {
    match verdict {
        AgentVerdict::Refuse(reason) => SqlPolicyDecision::RefuseByGate(*reason),
        AgentVerdict::Run => {
            let row = PolicyRow::ExecuteSqlReads;
            match policy.get(row) {
                PolicyLevel::Deny => SqlPolicyDecision::RefuseByPolicy(row),
                PolicyLevel::Ask => SqlPolicyDecision::Ask {
                    row,
                    is_write: false,
                },
                PolicyLevel::Auto => SqlPolicyDecision::RunRead,
            }
        }
        AgentVerdict::Approve(held, _) if held.mode == Mode::ReadOnly => {
            let row = PolicyRow::ExecuteSqlSensitiveReads;
            match policy.get(row) {
                PolicyLevel::Ask => SqlPolicyDecision::Ask {
                    row,
                    is_write: false,
                },
                // Sensitive reads never offer Auto; fail closed to Deny.
                PolicyLevel::Deny | PolicyLevel::Auto => SqlPolicyDecision::RefuseByPolicy(row),
            }
        }
        AgentVerdict::Approve(_, _) => {
            let row = PolicyRow::ExecuteSqlWrites;
            match policy.get(row) {
                PolicyLevel::Deny => SqlPolicyDecision::RefuseByPolicy(row),
                PolicyLevel::Ask => SqlPolicyDecision::Ask {
                    row,
                    is_write: true,
                },
                PolicyLevel::Auto => SqlPolicyDecision::RunWrite,
            }
        }
    }
}

/// Read `[settings.agent_policy]` directly from a `profiles.toml` file without
/// touching `crate::db` or the keychain, so the MCP shim can filter
/// `list_tools` on its own. Missing or unreadable files fall back to the
/// default policy.
pub(crate) fn read_saved_policy(path: &Path) -> AgentPolicy {
    #[derive(Deserialize)]
    struct File {
        settings: Option<Settings>,
    }
    #[derive(Deserialize)]
    struct Settings {
        agent_policy: Option<BTreeMap<String, String>>,
    }
    let Ok(text) = std::fs::read_to_string(path) else {
        return AgentPolicy::default();
    };
    let Ok(parsed) = toml::from_str::<File>(&text) else {
        return AgentPolicy::default();
    };
    AgentPolicy::from_stored(
        parsed
            .settings
            .as_ref()
            .and_then(|settings| settings.agent_policy.as_ref()),
    )
}

/// What follows every policy refusal: the user's setting, not the statement,
/// is what said no.
const ASK_THE_USER: &str = " The user can change this in DBDelve's AI Features settings; ask them.";

/// The message returned to an agent when a tool's row is denied by policy.
pub(crate) fn tool_denied_text(tool: Tool) -> String {
    if tool.is_live_edit() {
        return format!(
            "The `{}` tool is denied by DBDelve's AI Features policy. Setting Schema and plans, Reads or Open tabs to Deny turns off Live editing. Only the user can change those settings and share the dashboard again.",
            tool.name()
        );
    }
    format!(
        "The `{}` tool is denied by DBDelve's AI Features policy.{ASK_THE_USER}",
        tool.name()
    )
}

/// The message returned to an agent when an `execute_sql` class is denied by
/// policy. A denied write can still go to the user as a tab they run.
pub(crate) fn sql_class_denied_text(row: PolicyRow) -> String {
    match row {
        PolicyRow::ExecuteSqlReads => {
            format!("Read statements are denied by DBDelve's AI Features policy.{ASK_THE_USER}")
        }
        PolicyRow::ExecuteSqlWrites => format!(
            "Write statements are denied by DBDelve's AI Features policy.{ASK_THE_USER} Or \
             hand the statement to the user with open_query_tab."
        ),
        PolicyRow::ExecuteSqlSensitiveReads => format!(
            "Sensitive reads (files, URLs, or unlisted functions) are denied by DBDelve's AI \
             Features policy.{ASK_THE_USER}"
        ),
        other => format!(
            "{} are denied by DBDelve's AI Features policy.{ASK_THE_USER}",
            other.label()
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{db::Engine, sql::agent_gate};

    #[test]
    fn defaults_are_schema_and_reads_auto_writes_ask_sensitive_deny() {
        let policy = AgentPolicy::default();
        assert_eq!(policy.get(PolicyRow::Schema), PolicyLevel::Auto);
        assert_eq!(policy.get(PolicyRow::ExecuteSqlReads), PolicyLevel::Auto);
        assert_eq!(policy.get(PolicyRow::ExecuteSqlWrites), PolicyLevel::Ask);
        assert_eq!(
            policy.get(PolicyRow::ExecuteSqlSensitiveReads),
            PolicyLevel::Deny
        );
        assert_eq!(policy.get(PolicyRow::ReadQueryTab), PolicyLevel::Ask);
        assert_eq!(policy.get(PolicyRow::OpenTabs), PolicyLevel::Ask);
        for tool in Tool::ALL {
            assert_eq!(
                PolicyRow::from_tool(tool).is_none(),
                tool == Tool::ExecuteSql,
                "{tool:?}"
            );
        }
        assert_eq!(policy.to_stored(), None);
        assert_eq!(policy.listed_tool_count(), Tool::ALL.len());
    }

    #[test]
    fn missing_unknown_and_disallowed_entries_fall_back_to_default_never_more_permissive() {
        let mut raw = BTreeMap::new();
        raw.insert(
            "execute_sql_sensitive_reads".to_string(),
            "auto".to_string(),
        );
        raw.insert("execute_sql_writes".to_string(), "bogus".to_string());
        raw.insert("schema".to_string(), "allow_all".to_string());
        raw.insert("unknown_tool".to_string(), "auto".to_string());

        let policy = AgentPolicy::from_stored(Some(&raw));
        // Sensitive reads must NOT accept "auto"; it stays at its default Deny.
        assert_eq!(
            policy.get(PolicyRow::ExecuteSqlSensitiveReads),
            PolicyLevel::Deny
        );
        // Unknown values fall back to each row's default.
        assert_eq!(policy.get(PolicyRow::ExecuteSqlWrites), PolicyLevel::Ask);
        assert_eq!(policy.get(PolicyRow::Schema), PolicyLevel::Auto);

        // `set` also refuses Auto on sensitive reads.
        let mut live = AgentPolicy::default();
        assert!(!live.set(PolicyRow::ExecuteSqlSensitiveReads, PolicyLevel::Auto));
        assert_eq!(
            live.get(PolicyRow::ExecuteSqlSensitiveReads),
            PolicyLevel::Deny
        );
        assert!(live.set(PolicyRow::ExecuteSqlSensitiveReads, PolicyLevel::Ask));
        assert_eq!(
            live.get(PolicyRow::ExecuteSqlSensitiveReads),
            PolicyLevel::Ask
        );
    }

    #[test]
    fn policy_never_turns_a_gate_refuse_into_anything_else() {
        let mut permissive = AgentPolicy::default();
        for row in PolicyRow::ALL {
            let _ = permissive.set(row, PolicyLevel::Auto);
        }
        let _ = permissive.set(PolicyRow::ExecuteSqlSensitiveReads, PolicyLevel::Ask);

        let refused_statements = [
            "DROP TABLE t",
            "TRUNCATE TABLE t",
            "DELETE FROM t WHERE id = 1",
            "ALTER TABLE t DROP COLUMN a",
            "SET search_path = public",
            "SELECT 1; SELECT 2",
            "",
        ];
        for sql in refused_statements {
            let verdict = agent_gate(Engine::Postgres, sql, Mode::Full);
            assert!(
                matches!(verdict, AgentVerdict::Refuse(_)),
                "expected gate Refuse for {sql:?}, got {verdict:?}"
            );
            assert!(
                matches!(
                    resolve_sql(&permissive, &verdict),
                    SqlPolicyDecision::RefuseByGate(_)
                ),
                "policy changed gate Refuse for {sql:?}"
            );
        }
    }

    #[test]
    fn auto_write_is_still_held_back_by_read_only_mode_and_named_refusals() {
        let mut policy = AgentPolicy::default();
        assert!(policy.set(PolicyRow::ExecuteSqlWrites, PolicyLevel::Auto));

        // Read-only mode still refuses writes at the gate.
        let ro_verdict = agent_gate(Engine::Postgres, "UPDATE t SET a = 1", Mode::ReadOnly);
        assert_eq!(
            resolve_sql(&policy, &ro_verdict),
            SqlPolicyDecision::RefuseByGate(Refusal::NeedsMode {
                needed: Mode::ReadWrite,
                held: Mode::ReadOnly,
            })
        );

        // Read-write mode allows an UPDATE, and Auto runs it.
        let rw_verdict = agent_gate(Engine::Postgres, "UPDATE t SET a = 1", Mode::ReadWrite);
        assert_eq!(
            resolve_sql(&policy, &rw_verdict),
            SqlPolicyDecision::RunWrite
        );

        // Named refusals still fail even in Read-write/Full with Writes = Auto.
        for (sql, expected) in [
            ("DELETE FROM t WHERE id = 1", Refusal::Delete),
            ("DROP TABLE t", Refusal::Drop),
            ("TRUNCATE TABLE t", Refusal::Truncate),
            ("ALTER TABLE t DROP COLUMN a", Refusal::Alter),
        ] {
            let verdict = agent_gate(Engine::Postgres, sql, Mode::ReadWrite);
            assert_eq!(
                resolve_sql(&policy, &verdict),
                SqlPolicyDecision::RefuseByGate(expected),
                "{sql}"
            );
        }
    }

    #[test]
    fn resolve_sql_maps_every_class_and_level() {
        let read_verdict = agent_gate(Engine::Postgres, "SELECT 1", Mode::ReadWrite);
        let write_verdict = agent_gate(
            Engine::Postgres,
            "INSERT INTO t VALUES (1)",
            Mode::ReadWrite,
        );
        let egress_verdict = agent_gate(
            Engine::Postgres,
            "SELECT pg_read_file('a')",
            Mode::ReadWrite,
        );
        let unlisted_verdict = agent_gate(Engine::Postgres, "SELECT my_udf(1)", Mode::ReadWrite);
        let duckdb_path_verdict =
            agent_gate(Engine::DuckDb, "SELECT * FROM 'a.csv'", Mode::ReadOnly);

        // Defaults: reads Auto, writes Ask, sensitive reads Deny.
        let defaults = AgentPolicy::default();
        assert_eq!(
            resolve_sql(&defaults, &read_verdict),
            SqlPolicyDecision::RunRead
        );
        assert_eq!(
            resolve_sql(&defaults, &write_verdict),
            SqlPolicyDecision::Ask {
                row: PolicyRow::ExecuteSqlWrites,
                is_write: true,
            }
        );
        for sensitive in [&egress_verdict, &unlisted_verdict, &duckdb_path_verdict] {
            assert_eq!(
                resolve_sql(&defaults, sensitive),
                SqlPolicyDecision::RefuseByPolicy(PolicyRow::ExecuteSqlSensitiveReads)
            );
        }

        // Flip every class.
        let mut flipped = AgentPolicy::default();
        flipped.set(PolicyRow::ExecuteSqlReads, PolicyLevel::Ask);
        flipped.set(PolicyRow::ExecuteSqlWrites, PolicyLevel::Deny);
        flipped.set(PolicyRow::ExecuteSqlSensitiveReads, PolicyLevel::Ask);
        assert_eq!(
            resolve_sql(&flipped, &read_verdict),
            SqlPolicyDecision::Ask {
                row: PolicyRow::ExecuteSqlReads,
                is_write: false,
            }
        );
        assert_eq!(
            resolve_sql(&flipped, &write_verdict),
            SqlPolicyDecision::RefuseByPolicy(PolicyRow::ExecuteSqlWrites)
        );
        for sensitive in [&egress_verdict, &unlisted_verdict, &duckdb_path_verdict] {
            assert_eq!(
                resolve_sql(&flipped, sensitive),
                SqlPolicyDecision::Ask {
                    row: PolicyRow::ExecuteSqlSensitiveReads,
                    is_write: false,
                }
            );
        }

        // Reads Deny.
        flipped.set(PolicyRow::ExecuteSqlReads, PolicyLevel::Deny);
        assert_eq!(
            resolve_sql(&flipped, &read_verdict),
            SqlPolicyDecision::RefuseByPolicy(PolicyRow::ExecuteSqlReads)
        );
    }

    #[test]
    fn stored_round_trip_and_list_tools_omits_denied_schema_tools() {
        let mut policy = AgentPolicy::default();
        policy.set(PolicyRow::OpenTabs, PolicyLevel::Deny);
        policy.set(PolicyRow::Schema, PolicyLevel::Ask);
        policy.set(PolicyRow::ExecuteSqlWrites, PolicyLevel::Auto);
        policy.set(PolicyRow::ExecuteSqlSensitiveReads, PolicyLevel::Ask);

        let stored = policy.to_stored().expect("non-default policy serializes");
        assert_eq!(stored.len(), 4);
        assert_eq!(AgentPolicy::from_stored(Some(&stored)), policy);

        assert!(!policy.tool_listed(Tool::OpenTable));
        assert!(!policy.tool_listed(Tool::OpenQueryTab));
        assert!(policy.tool_listed(Tool::DescribeTable));
        assert!(policy.tool_listed(Tool::ExecuteSql));
        assert_eq!(policy.listed_tool_count(), Tool::ALL.len() - 6);
    }

    #[test]
    fn live_dashboard_access_respects_every_denied_policy_at_listing_and_dispatch() {
        for row in [
            PolicyRow::Schema,
            PolicyRow::ExecuteSqlReads,
            PolicyRow::OpenTabs,
        ] {
            let mut policy = AgentPolicy::default();
            policy.set(row, PolicyLevel::Deny);
            for tool in [
                Tool::ListDashboards,
                Tool::InspectDashboard,
                Tool::UpdateDashboard,
            ] {
                assert_eq!(policy.tool_level(tool), Some(PolicyLevel::Deny));
                assert!(!policy.tool_listed(tool));
                let refusal = tool_denied_text(tool);
                assert!(refusal.contains(tool.name()));
                assert!(refusal.contains(row.label()));
                assert!(refusal.contains("Live editing"));
            }
        }
    }
}
