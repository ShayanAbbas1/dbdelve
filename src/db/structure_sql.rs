//! Clipboard-only PostgreSQL structure changes. The draft has no session or editor.
use super::{Engine, IndexKind, RelationKind, Structure, Target};
use sqlparser::{
    dialect::PostgreSqlDialect,
    parser::Parser,
    tokenizer::{Token, Tokenizer, Whitespace},
};
use std::rc::Rc;

impl Target {
    pub(crate) fn drafts_structure(self, kind: RelationKind) -> bool {
        self == Self::built_in(Engine::Postgres)
            && matches!(kind, RelationKind::Table | RelationKind::PartitionedTable)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Change {
    Add,
    Rename,
    Type,
    SetNotNull,
    DropNotNull,
    SetDefault,
    DropDefault,
    Drop,
    Index,
    Unique,
    Foreign,
    DropIndex,
    DropUnique,
    DropForeign,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Invalid {
    Name,
    Column,
    Type,
    Default,
    Object,
    ObjectName,
    Columns,
    Reference,
}

#[derive(Clone)]
struct Key {
    name: String,
    drop: Change,
    columns: Vec<String>,
}

#[derive(Clone, Default)]
pub(crate) struct Table {
    schema: String,
    pub(crate) qualified: String,
    columns: Rc<Vec<String>>,
    keys: Rc<Vec<Key>>,
    reserved: Rc<Vec<String>>,
}

impl Table {
    pub(crate) fn new(schema: &str, name: &str, structure: &Structure) -> Self {
        let mut reserved = vec![name.to_owned()];
        let mut keys = Vec::new();
        for c in &structure.constraints {
            let drop = if c.definition.starts_with("UNIQUE ") {
                Change::DropUnique
            } else if c.definition.starts_with("FOREIGN KEY ") {
                Change::DropForeign
            } else {
                reserved.push(c.name.clone());
                continue;
            };
            let columns = c
                .definition
                .split_once('(')
                .and_then(|(_, list)| {
                    let mut parser = Parser::new(&PostgreSqlDialect {}).try_with_sql(list).ok()?;
                    let ids = parser
                        .parse_comma_separated(|p| p.parse_identifier())
                        .ok()?;
                    Some(ids.into_iter().map(|id| id.value).collect())
                })
                .unwrap_or_default();
            keys.push(Key {
                name: c.name.clone(),
                drop,
                columns,
            });
        }
        // Constraint-backed indexes disappear through DROP CONSTRAINT.
        for i in &structure.indexes {
            if i.kind == IndexKind::Primary
                || structure.constraints.iter().any(|c| {
                    c.name == i.name
                        && ["UNIQUE ", "PRIMARY KEY ", "EXCLUDE "]
                            .iter()
                            .any(|p| c.definition.starts_with(p))
                })
            {
                continue;
            }
            // Only direct key columns are known locally. Expressions, predicates
            // and INCLUDE dependencies require PostgreSQL's dependency catalog.
            let columns = i
                .columns
                .iter()
                .filter_map(|column| {
                    let mut parser = Parser::new(&PostgreSqlDialect {})
                        .try_with_sql(column)
                        .ok()?;
                    let id = parser.parse_identifier().ok()?;
                    (!matches!(parser.peek_token().token, Token::LParen | Token::Period))
                        .then_some(id.value)
                })
                .collect();
            keys.push(Key {
                name: i.name.clone(),
                drop: Change::DropIndex,
                columns,
            });
        }
        Self {
            schema: schema.into(),
            qualified: Engine::Postgres.qualified(schema, name),
            columns: Rc::new(structure.columns.iter().map(|c| c.name.clone()).collect()),
            reserved: Rc::new(reserved),
            keys: Rc::new(keys),
        }
    }

    pub(crate) fn choices(&self, change: Change) -> Vec<&str> {
        match change {
            Change::DropIndex | Change::DropUnique | Change::DropForeign => self
                .keys
                .iter()
                .filter(|k| k.drop == change)
                .map(|k| k.name.as_str())
                .collect(),
            _ => self.columns.iter().map(String::as_str).collect(),
        }
    }

    fn available(&self, name: &str) -> bool {
        valid_name(name)
            && !self.keys.iter().any(|k| k.name == name)
            && !self.reserved.iter().any(|n| n == name)
    }
}
fn valid_name(s: &str) -> bool {
    !s.trim().is_empty() && s.len() <= 63 && !s.contains('\0')
}

fn quote(s: &str) -> String {
    Engine::Postgres.quote_identifier(s)
}

// Parse identifier lists as tokens so quoted commas and doubled quotes
// survive. Only names are copied into SQL, never the raw reference field.
fn names(input: &str, reference: bool) -> Option<(String, Vec<String>)> {
    let mut tokens = Tokenizer::new(&PostgreSqlDialect {}, input)
        .tokenize()
        .ok()?
        .into_iter()
        .filter(|t| !matches!(t, Token::Whitespace(_)));
    let ident = |token| {
        let Token::Word(word) = token else {
            return None;
        };
        let value = match word.quote_style {
            Some('"') => word.value,
            None => word.value.to_ascii_lowercase(),
            _ => return None,
        };
        valid_name(&value).then_some(value)
    };
    let mut table = String::new();
    if reference {
        let schema = ident(tokens.next()?)?;
        if tokens.next()? != Token::Period {
            return None;
        }
        table = Engine::Postgres.qualified(&schema, &ident(tokens.next()?)?);
        if tokens.next()? != Token::LParen {
            return None;
        }
    }
    let mut columns = vec![];
    loop {
        let name = ident(tokens.next()?)?;
        if columns.contains(&name) {
            return None;
        }
        columns.push(name);
        match tokens.next() {
            Some(Token::Comma) => continue,
            Some(Token::RParen) if reference && tokens.next().is_none() => break,
            None if !reference => break,
            _ => return None,
        }
    }
    Some((table, columns))
}

fn quoted_list(names: &[String]) -> String {
    names
        .iter()
        .map(|s| quote(s))
        .collect::<Vec<_>>()
        .join(", ")
}

// Keep the user's spelling, but require the entire field to be one fragment.
// A trailing line comment would swallow the statement terminator.
fn fragment(value: &str, expression: bool) -> bool {
    let dialect = PostgreSqlDialect {};
    let Ok(tokens) = Tokenizer::new(&dialect, value).tokenize() else {
        return false;
    };
    if tokens.iter().any(|token| {
        matches!(
            token,
            Token::Whitespace(Whitespace::SingleLineComment { .. }) | Token::Placeholder(_)
        )
    }) {
        return false;
    }
    if tokens.iter().any(|token| {
        matches!(token, Token::Word(w) if w.quote_style.is_none() &&
        (["SELECT","DEFAULT","UNSIGNED"].iter().any(|k| w.value.eq_ignore_ascii_case(k))
        || (!expression && w.value.eq_ignore_ascii_case("NULL"))))
    }) {
        return false;
    }
    let mut parser = Parser::new(&dialect).with_tokens(tokens);
    let parsed = if expression {
        parser.parse_expr().is_ok()
    } else {
        parser.parse_data_type().is_ok()
    };
    parsed && parser.peek_token().token == Token::EOF
}

impl Change {
    /// Advance the available names only after a complete change, so later
    /// selectors and the copied script always refer to the same table state.
    pub(crate) fn statement(
        self,
        draft: &mut Table,
        name: &str,
        value: &str,
        reference: &str,
    ) -> Result<String, Invalid> {
        let table = &draft.qualified;
        let object = quote(name);
        match self {
            Self::Index | Self::Unique | Self::Foreign => {
                if !draft.available(name) {
                    return Err(Invalid::ObjectName);
                }
                let (_, mut local) = names(value, false).ok_or(Invalid::Columns)?;
                if local.iter().any(|c| !draft.columns.contains(c)) {
                    return Err(Invalid::Columns);
                }
                let list = quoted_list(&local);
                if self == Self::Index {
                    Rc::make_mut(&mut draft.keys).push(Key {
                        name: name.into(),
                        columns: local,
                        drop: Self::DropIndex,
                    });
                    return Ok(format!("CREATE INDEX {object} ON {table} ({list});"));
                }
                let clause = if self == Self::Unique {
                    Rc::make_mut(&mut draft.keys).push(Key {
                        name: name.into(),
                        columns: local,
                        drop: Self::DropUnique,
                    });
                    format!("UNIQUE ({list})")
                } else {
                    let (parent, remote) = names(reference, true).ok_or(Invalid::Reference)?;
                    if remote.len() != local.len()
                        || (parent == *table && remote.iter().any(|c| !draft.columns.contains(c)))
                    {
                        return Err(Invalid::Reference);
                    }
                    if parent == *table {
                        local.extend(remote.iter().cloned());
                    }
                    Rc::make_mut(&mut draft.keys).push(Key {
                        name: name.into(),
                        columns: local,
                        drop: Self::DropForeign,
                    });
                    format!(
                        "FOREIGN KEY ({list}) REFERENCES {parent} ({})",
                        quoted_list(&remote)
                    )
                };
                Ok(format!(
                    "ALTER TABLE {table} ADD CONSTRAINT {object} {clause};"
                ))
            }
            Self::DropIndex | Self::DropUnique | Self::DropForeign => {
                let index = draft
                    .keys
                    .iter()
                    .position(|k| k.name == name && k.drop == self)
                    .ok_or(Invalid::Object)?;
                Rc::make_mut(&mut draft.keys).remove(index);
                if self == Self::DropIndex {
                    Ok(format!(
                        "DROP INDEX {};",
                        Engine::Postgres.qualified(&draft.schema, name)
                    ))
                } else {
                    Ok(format!("ALTER TABLE {table} DROP CONSTRAINT {object};"))
                }
            }
            _ => {
                let sql = self.column_statement(table, &mut draft.columns, name, value)?;
                if self == Self::Drop {
                    Rc::make_mut(&mut draft.keys)
                        .retain(|key| !key.columns.iter().any(|c| c == name));
                } else if self == Self::Rename {
                    for key in Rc::make_mut(&mut draft.keys) {
                        for column in &mut key.columns {
                            if column == name {
                                *column = value.to_owned();
                            }
                        }
                    }
                }
                Ok(sql)
            }
        }
    }

    fn column_statement(
        self,
        table: &str,
        columns: &mut Rc<Vec<String>>,
        name: &str,
        value: &str,
    ) -> Result<String, Invalid> {
        let fresh = |s: &str| valid_name(s) && !columns.iter().any(|c| c == s);
        let column = quote(name);
        let index = columns.iter().position(|c| c == name);
        let clause = match (self, index) {
            (Self::Add, _) => {
                if !fresh(name) {
                    return Err(Invalid::Name);
                }
                if !fragment(value, false) {
                    return Err(Invalid::Type);
                }
                Rc::make_mut(columns).push(name.to_owned());
                format!("ADD COLUMN {column} {}", value.trim())
            }
            (_, None) => return Err(Invalid::Column),
            (Self::Rename, Some(index)) => {
                if !fresh(value) {
                    return Err(Invalid::Name);
                }
                Rc::make_mut(columns)[index] = value.to_owned();
                format!("RENAME COLUMN {column} TO {}", quote(value))
            }
            (Self::Drop, Some(index)) => {
                Rc::make_mut(columns).remove(index);
                format!("DROP COLUMN {column}")
            }
            (Self::Type, _) if fragment(value, false) => {
                format!("ALTER COLUMN {column} TYPE {}", value.trim())
            }
            (Self::Type, _) => return Err(Invalid::Type),
            (Self::SetNotNull, _) => format!("ALTER COLUMN {column} SET NOT NULL"),
            (Self::DropNotNull, _) => format!("ALTER COLUMN {column} DROP NOT NULL"),
            (Self::SetDefault, _) if fragment(value, true) => {
                format!("ALTER COLUMN {column} SET DEFAULT {}", value.trim())
            }
            (Self::SetDefault, _) => return Err(Invalid::Default),
            (Self::DropDefault, _) => format!("ALTER COLUMN {column} DROP DEFAULT"),
            _ => unreachable!("index and constraint operations handled above"),
        };
        Ok(format!("ALTER TABLE {table} {clause};"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_postgres_tables_offer_the_draft() {
        let postgres = Target::built_in(Engine::Postgres);
        assert!(postgres.drafts_structure(RelationKind::Table));
        assert!(postgres.drafts_structure(RelationKind::PartitionedTable));
        assert!(!postgres.drafts_structure(RelationKind::View));
        assert!(!Target::built_in(Engine::MySql).drafts_structure(RelationKind::Table));
    }

    #[test]
    fn changes_follow_the_names_established_by_the_previous_statement() {
        let mut columns = Rc::new(vec![]);
        let mut step = |op: Change, name: &str, value: &str| {
            op.column_statement("\"s\".\"t\"", &mut columns, name, value)
        };
        assert_eq!(
            step(Change::Add, "a", "numeric(9, 2)").unwrap(),
            r#"ALTER TABLE "s"."t" ADD COLUMN "a" numeric(9, 2);"#
        );
        assert_eq!(step(Change::Add, "a", "int"), Err(Invalid::Name));
        assert_eq!(
            step(Change::Rename, "a", "b\"c").unwrap(),
            r#"ALTER TABLE "s"."t" RENAME COLUMN "a" TO "b""c";"#
        );
        assert_eq!(step(Change::Drop, "a", ""), Err(Invalid::Column));
        for (op, value, suffix) in [
            (Change::Type, "text", "TYPE text"),
            (Change::SetDefault, "'a;b'", "SET DEFAULT 'a;b'"),
            (Change::DropDefault, "", "DROP DEFAULT"),
            (Change::SetNotNull, "", "SET NOT NULL"),
            (Change::DropNotNull, "", "DROP NOT NULL"),
        ] {
            assert_eq!(
                step(op, "b\"c", value).unwrap(),
                format!(r#"ALTER TABLE "s"."t" ALTER COLUMN "b""c" {suffix};"#)
            );
        }
        assert_eq!(
            step(Change::Drop, "b\"c", "").unwrap(),
            r#"ALTER TABLE "s"."t" DROP COLUMN "b""c";"#
        );
        assert!(columns.is_empty());
    }

    #[test]
    fn dropping_a_renamed_column_releases_its_dependent_names() {
        let mut table = Table::new("s", "t", &Structure::default());
        Change::Add.statement(&mut table, "a", "int", "").unwrap();
        Change::Add.statement(&mut table, "b", "int", "").unwrap();
        Change::Index
            .statement(&mut table, "idx", "a,b", "")
            .unwrap();
        Change::Unique.statement(&mut table, "uq", "a", "").unwrap();
        Change::Foreign
            .statement(&mut table, "fk", "a", "s.parent(id)")
            .unwrap();
        Change::Rename.statement(&mut table, "a", "c", "").unwrap();
        Change::Drop.statement(&mut table, "c", "", "").unwrap();
        assert_eq!(
            Change::DropIndex.statement(&mut table, "idx", "", ""),
            Err(Invalid::Object)
        );
        assert!(table.keys.is_empty());
        Change::Index.statement(&mut table, "idx", "b", "").unwrap();
    }

    #[test]
    fn composite_keys_quote_each_name_and_follow_drops() {
        let mut draft = Table::new("s", "orders", &Structure::default());
        let mut step = |op: Change, name: &str, value: &str, reference: &str| {
            op.statement(&mut draft, name, value, reference)
        };
        step(Change::Add, "id", "int", "").unwrap();
        step(Change::Add, "A,B", "text", "").unwrap();
        let columns = r#"id, "A,B""#;
        assert_eq!(
            step(Change::Index, "by id", columns, "").unwrap(),
            r#"CREATE INDEX "by id" ON "s"."orders" ("id", "A,B");"#
        );
        assert_eq!(
            step(Change::Unique, "by id", columns, ""),
            Err(Invalid::ObjectName)
        );
        assert_eq!(
            step(Change::DropIndex, "by id", "", "").unwrap(),
            r#"DROP INDEX "s"."by id";"#
        );
        assert_eq!(
            step(Change::Unique, "pair", columns, "").unwrap(),
            r#"ALTER TABLE "s"."orders" ADD CONSTRAINT "pair" UNIQUE ("id", "A,B");"#
        );
        assert_eq!(
            step(Change::DropIndex, "pair", "", ""),
            Err(Invalid::Object)
        );
        assert_eq!(
            step(Change::DropUnique, "pair", "", "").unwrap(),
            r#"ALTER TABLE "s"."orders" DROP CONSTRAINT "pair";"#
        );
        for invalid in ["public.p(id)", "p(id,code)", "public.p(id,code);SELECT 1"] {
            assert_eq!(
                step(Change::Foreign, "fk", columns, invalid),
                Err(Invalid::Reference)
            );
        }
        assert_eq!(
            step(
                Change::Foreign,
                "fk",
                columns,
                r#"public."Parent"(id,code)"#
            )
            .unwrap(),
            r#"ALTER TABLE "s"."orders" ADD CONSTRAINT "fk" FOREIGN KEY ("id", "A,B") REFERENCES "public"."Parent" ("id", "code");"#
        );
        assert_eq!(
            step(Change::DropForeign, "fk", "", "").unwrap(),
            r#"ALTER TABLE "s"."orders" DROP CONSTRAINT "fk";"#
        );
        for invalid in ["id,id", "missing", "id); SELECT 1", "id,"] {
            assert_eq!(
                step(Change::Index, "idx", invalid, ""),
                Err(Invalid::Columns)
            );
        }
    }

    #[test]
    fn a_constraint_owned_index_is_only_dropped_as_a_constraint() {
        use crate::db::{Index, NamedDefinition};
        let mut structure = Structure::default();
        structure.constraints.push(NamedDefinition {
            name: "orders_code".into(),
            definition: "UNIQUE (code)".into(),
        });
        for name in ["orders_code", "standalone"] {
            structure.indexes.push(Index {
                name: name.into(),
                kind: IndexKind::Unique,
                columns: vec!["code".into()],
                predicate: None,
                definition: String::new(),
            });
        }
        let table = Table::new("public", "orders", &structure);
        assert_eq!(table.choices(Change::DropIndex).as_slice(), ["standalone"]);
        assert_eq!(
            table.choices(Change::DropUnique).as_slice(),
            ["orders_code"]
        );
    }

    #[test]
    fn unfinished_or_extra_sql_does_not_advance_the_draft() {
        assert!(fragment("'--'", true));
        assert!(fragment("now()", true));
        assert!(fragment("timestamp with time zone", false));
        let mut columns = Rc::new(vec!["a".to_owned()]);
        for value in ["$1", "DEFAULT", "SELECT"] {
            assert!(!fragment(value, true));
        }
        for value in [
            "int unsigned",
            "NULL",
            "SELECT",
            "",
            "text; SELECT 1",
            "int, DROP COLUMN a",
            "int --",
        ] {
            assert_eq!(
                Change::Add.column_statement("t", &mut columns, "b", value),
                Err(Invalid::Type)
            );
        }
        assert_eq!(
            Change::SetDefault.column_statement("t", &mut columns, "a", "now(); SELECT 1"),
            Err(Invalid::Default)
        );
        assert_eq!(columns.as_slice(), ["a"]);
    }
}
