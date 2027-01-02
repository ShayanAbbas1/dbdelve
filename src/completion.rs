//! What the editor offers while you type.
//!
//! gpui-component's input already owns the whole completion surface — the
//! popup under the caret, its scroll, the arrow keys, `enter` to accept and
//! `escape` to dismiss — behind one trait with two required methods. None of
//! it needs a language server; `lsp_types` is only the vocabulary. So this
//! module is the part that is dbdelve's: which identifiers are worth offering
//! for the text in front of the cursor.
//!
//! Every object offered comes from the catalog the explorer already loaded, so
//! the popup can never name a relation the tree does not show; the rest is the
//! dialect's keywords and built-in functions and values. Nothing here
//! runs SQL and nothing here edits the buffer: an accepted row is a
//! [`TextEdit`] over the word being typed, and the input applies it.
//!
//! **This is a lexer, not a parser.** Which identifiers make sense at a
//! caret is decided by the last keyword before it and by the relations named
//! in the statement, both found by scanning tokens. A parse tree would be the
//! principled answer and is the wrong tool here: half-typed SQL is a parse
//! error by definition — `SELECT * FROM ` is exactly the text a user most
//! wants completed and exactly the text `tree_sitter_sequel` returns an
//! `ERROR` node for. The one job a scan genuinely cannot do is know it is
//! inside a string literal, and [`enclosing`] does that job on its own.

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    ops::Range,
    rc::Rc,
    sync::Arc,
};

use gpui::{App, Context, Entity, EntityId, Result, Task, WeakEntity, Window};
use gpui_component::input::{
    CompletionProvider, DefinitionProvider, EditorState, Rope, RopeExt, ShowDocumentHandler,
};
use lsp_types::{
    CompletionContext, CompletionItem, CompletionItemKind, CompletionResponse, CompletionTextEdit,
    CompletionTriggerKind, Documentation, LocationLink, MarkupContent, MarkupKind,
    ShowDocumentParams, TextEdit,
};

use crate::{
    Workspace,
    db::{
        Builtin, BuiltinKind, Catalog, Engine, ForeignKey, Reference, Relation, RelationKind,
        Schema, StringPrefix, Structure, Syntax,
    },
    filter::Operator,
    fuzzy::{Fuzzy, Query},
    mql::{self, Completing},
    redis_cmd, sql,
};

/// What is known about one relation's columns.
///
/// The catalog does not carry them. Fetching every column of every relation at
/// connect was the first implementation and it does not scale: on a large
/// schema that is a multi-million-row result, buffered whole by the driver
/// before dbdelve sees a row, then held for the life of the connection and
/// duplicated into this provider's snapshot -- all of it paid before the user
/// has typed anything, and most of it for relations they will never mention.
///
/// So a relation's columns are fetched when a statement first names it, and
/// kept. What a session holds is bounded by what it actually wrote about.
#[derive(Clone, Debug)]
pub enum ColumnState {
    /// Asked for, not back yet, and how many attempts have already failed.
    /// Held so a relation is asked about once rather than on every keystroke
    /// until it lands.
    Loading(u8),
    Loaded(Described),
    /// That many attempts have failed. Retried while it is under
    /// [`FETCH_ATTEMPTS`], and then not again for this connection.
    ///
    /// Neither extreme is right here. Never retrying means one blip -- or one
    /// statement timeout, which bounds dbdelve's own catalog queries too -- kills
    /// completion for that relation silently, for the rest of the session.
    /// Always retrying means a describe per keystroke, and every one of them
    /// queues on the connection mutex behind the last, so a slow failure would
    /// freeze the profile rather than degrade it.
    Failed(u8),
}

/// What a describe told completion about one relation: its columns, and the
/// foreign keys a `JOIN` onto it or from it would follow.
#[derive(Clone, Debug, Default)]
pub struct Described {
    pub columns: Vec<String>,
    /// The values each enum column holds, by its name. No other column is here.
    pub choices: HashMap<String, Vec<String>>,
    pub foreign_keys: Vec<ForeignKey>,
    /// Empty when the describe did not ask who points back, which it only
    /// does while joins are being suggested.
    pub referenced_by: Vec<Reference>,
}

impl From<&Structure> for Described {
    fn from(structure: &Structure) -> Self {
        Self {
            columns: structure
                .columns
                .iter()
                .map(|column| column.name.clone())
                .collect(),
            choices: structure
                .columns
                .iter()
                .filter(|column| !column.choices.is_empty())
                .map(|column| (column.name.clone(), column.choices.clone()))
                .collect(),
            foreign_keys: structure.foreign_keys.clone(),
            referenced_by: structure.referenced_by.clone(),
        }
    }
}

/// How many times a relation's columns are asked for before dbdelve stops.
const FETCH_ATTEMPTS: u8 = 3;

/// How many relations' columns may be asked for at once. Each describe queues
/// on the session's one lock, so more in flight are no sooner back and only
/// hold more of the blocking pool, which a name in a few hundred schemas would
/// otherwise fill. One left over is asked for on a later keystroke.
const FETCHES_IN_FLIGHT: usize = 4;

/// Columns by schema and relation, shared between the provider that reads them
/// and the workspace that fills them. `Rc` rather than `Arc` because both live
/// on the foreground thread; the fetch itself is a background task that hands
/// its result back before it touches this.
pub type ColumnCache = Rc<RefCell<HashMap<(String, String), ColumnState>>>;

/// A connection's column caches, one per database: a relation of the same
/// schema and name in two of them has columns and enum values of its own in
/// each.
#[derive(Default)]
pub struct ColumnCaches(RefCell<HashMap<Option<String>, ColumnCache>>);

impl ColumnCaches {
    /// The cache of `database`, `None` for the connection's own.
    pub fn of(&self, database: Option<&str>) -> ColumnCache {
        let mut caches = self.0.borrow_mut();
        caches
            .entry(database.map(str::to_string))
            .or_default()
            .clone()
    }

    /// Start `database` on a new cache, its catalog having been read again. A
    /// fetch still out writes into the one left behind.
    pub fn forget(&self, database: &str) {
        self.0.borrow_mut().remove(&Some(database.to_string()));
    }
}

/// Schema and relation pairs whose columns a completion wanted and the cache
/// did not hold.
type Wanted = Vec<(String, String)>;

/// How many rows the popup is allowed. The list is already ranked, so the tail
/// of a 4,000-column database is not what anyone is scrolling for.
const MAX_ITEMS: usize = 50;

/// The keywords worth completing: the ones that carry a statement's shape.
///
/// Deliberately not the full reserved-word list of three engines. A completion
/// list is a menu, and a menu of four hundred keywords is a wall — these are
/// the ones long enough to be worth not typing and common enough to be worth
/// ranking above a column that happens to fuzzy-match.
const KEYWORDS: &[&str] = &[
    "AND",
    "AS",
    "ASC",
    "BETWEEN",
    "BY",
    "CASE",
    "CAST",
    "COALESCE",
    "CROSS JOIN",
    "DESC",
    "DISTINCT",
    "ELSE",
    "END",
    "EXCEPT",
    "EXISTS",
    "FALSE",
    "FROM",
    "FULL JOIN",
    "GROUP BY",
    "HAVING",
    "ILIKE",
    "IN",
    "INNER JOIN",
    "INSERT INTO",
    "INTERSECT",
    "IS NOT NULL",
    "IS NULL",
    "JOIN",
    "LATERAL",
    "LEFT JOIN",
    "LIKE",
    "LIMIT",
    "NOT",
    "NULL",
    "NULLS FIRST",
    "NULLS LAST",
    "OFFSET",
    "ON",
    "OR",
    "ORDER BY",
    "OVER",
    "PARTITION BY",
    "RETURNING",
    "RIGHT JOIN",
    "SELECT",
    "SET",
    "THEN",
    "TRUE",
    "UNION",
    "UNION ALL",
    "UPDATE",
    "USING",
    "VALUES",
    "WHEN",
    "WHERE",
    "WITH",
];

/// Offer these in the query editor, but keep them out of `is_keyword`.
/// A type such as `text` can also be a table name or alias.
const DEFINITION_WORDS: &[&str] = &[
    "ALTER",
    "BIGINT",
    "BOOLEAN",
    "CHECK",
    "COLUMN",
    "CONSTRAINT",
    "CREATE",
    "DECIMAL",
    "DEFAULT",
    "FOREIGN KEY",
    "INTEGER",
    "NOT NULL",
    "PRIMARY KEY",
    "REFERENCES",
    "SMALLINT",
    "TABLE",
    "TEXT",
    "UNIQUE",
    "VARCHAR",
];

/// Keywords after which an identifier names a relation.
const SOURCE_KEYWORDS: &[&str] = &["from", "join", "update", "into", "table"];

/// What can stand right behind a table's name and open the next clause or join,
/// where `sources` reads an alias. Kept out of `is_keyword`: most of these are
/// free to be an alias on some engine, whose columns that would lose.
const CLAUSE_OPENERS: &[&str] = &[
    "all",
    "anti",
    "any",
    "array",
    "asof",
    "default",
    "fetch",
    "final",
    "for",
    "force",
    "format",
    "global",
    "ignore",
    "lock",
    "natural",
    "pivot",
    "positional",
    "prewhere",
    "qualify",
    "sample",
    "semi",
    "settings",
    "straight_join",
    "tablesample",
    "unpivot",
    "use",
    "window",
];

/// A completion the popup can offer, before it is ranked.
struct Candidate {
    label: String,
    /// The grey text beside the label — the schema a relation is in, the
    /// relation a column belongs to. What tells two `id`s apart.
    detail: Option<String>,
    kind: CompletionItemKind,
    /// Whether accepting it writes the relation under the schema in `detail`.
    /// A flag rather than the name, which is spelled only for the few that
    /// survive ranking; ranking reads the label alone either way.
    qualified: bool,
    quotes: NameQuotes,
    /// The built-in it offers, whose call and documentation are spelled, like
    /// a qualified name, only for the few that survive ranking.
    builtin: Option<&'static Builtin>,
    /// The alias a relation is written with, where one belongs.
    alias: Option<String>,
    /// The condition that joins it to a relation the statement already
    /// holds, spelled with that alias.
    on: Option<String>,
}

impl Candidate {
    fn new(label: impl Into<String>, detail: Option<String>, kind: CompletionItemKind) -> Self {
        Self {
            label: label.into(),
            detail,
            kind,
            qualified: false,
            quotes: NameQuotes::Bare,
            builtin: None,
            alias: None,
            on: None,
        }
    }

    fn qualified(self, qualified: bool) -> Self {
        Self { qualified, ..self }
    }

    fn builtin(builtin: &'static Builtin) -> Self {
        let (detail, kind) = match builtin.kind {
            BuiltinKind::Function => ("function", CompletionItemKind::FUNCTION),
            BuiltinKind::Aggregate => ("aggregate", CompletionItemKind::FUNCTION),
            BuiltinKind::Window => ("window", CompletionItemKind::FUNCTION),
            BuiltinKind::Value => ("value", CompletionItemKind::CONSTANT),
        };
        Self {
            builtin: Some(builtin),
            ..Self::new(builtin.name, Some(detail.to_string()), kind)
        }
    }

    fn is_identifier(&self) -> bool {
        matches!(
            self.kind,
            CompletionItemKind::STRUCT
                | CompletionItemKind::INTERFACE
                | CompletionItemKind::FIELD
                | CompletionItemKind::MODULE
        )
    }

    /// What accepting it writes into the buffer.
    ///
    /// A function is written up to its open parenthesis, ready for the first
    /// argument, and closed as well when it takes none.
    fn written(&self, engine: Engine) -> String {
        if let Some(builtin) = self.builtin {
            return match (builtin.kind, builtin.args) {
                (BuiltinKind::Value, _) => builtin.name.to_string(),
                (_, "") => format!("{}()", builtin.name),
                _ => format!("{}(", builtin.name),
            };
        }
        if engine.syntax() != Syntax::Sql || !self.is_identifier() {
            return self.label.clone();
        }
        let name = match (self.quotes, self.qualified, &self.detail) {
            (NameQuotes::Paired(close), _, _) => {
                return engine.spec().escape_identifier(&self.label, close);
            }
            (NameQuotes::Open(close), _, _) => {
                format!(
                    "{}{close}",
                    engine.spec().escape_identifier(&self.label, close)
                )
            }
            (NameQuotes::Bare, true, Some(schema)) => format!(
                "{}.{}",
                catalog_identifier(engine, schema),
                catalog_identifier(engine, &self.label)
            ),
            _ => catalog_identifier(engine, &self.label),
        };
        format!("{name}{}", self.aliasing())
    }

    /// The alias and join condition that follow the name, in the buffer and
    /// in the popup alike, so the row shows what accepting it writes.
    fn aliasing(&self) -> String {
        match (&self.alias, &self.on) {
            (Some(alias), Some(on)) => format!(" {alias} ON {on}"),
            (Some(alias), None) => format!(" {alias}"),
            (None, Some(on)) => format!(" ON {on}"),
            (None, None) => String::new(),
        }
    }

    /// A built-in's sentence over its signature.
    ///
    /// The sentence leads because a menu too narrow to sit beside its
    /// documentation shows only the first line of it. The fence names no
    /// language: a language's tag is drawn over the end of a wrapped line, and
    /// its highlighter colours `with` in `timestamp with time zone` as a
    /// keyword.
    fn documentation(&self) -> Option<Documentation> {
        let builtin = self.builtin?;
        let signature = match builtin.kind {
            BuiltinKind::Value => format!("{} → {}", builtin.name, builtin.returns),
            _ => format!("{}({}) → {}", builtin.name, builtin.args, builtin.returns),
        };
        Some(Documentation::MarkupContent(MarkupContent {
            kind: MarkupKind::Markdown,
            value: format!("{}\n\n```\n{signature}\n```", builtin.doc),
        }))
    }
}

/// The completion source for a connected profile's editor.
///
/// Holds a snapshot rather than a live handle. The catalog is replaced whole
/// when it reloads, and so is this — see `Workspace::install_completions`.
pub struct SchemaCompletions {
    engine: Engine,
    catalog: Arc<Catalog>,
    columns: ColumnCache,
    /// The database `columns` are of, where that is not the catalog's.
    other: Option<String>,
    qualify: bool,
    /// Whether a relation completed after `FROM` or `JOIN` is given an alias,
    /// and one after `JOIN` the condition its foreign keys imply.
    alias: bool,
    /// Who to ask when a relation's columns are wanted and not yet held.
    ///
    /// `None` only in this module's own tests, which drive [`Self::items`]
    /// against a pre-filled cache and never reach the fetch.
    workspace: Option<WeakEntity<Workspace>>,
    /// The matcher scores through `&mut self` and the trait hands us `&self`.
    /// One matcher reused rather than one per keystroke, as the palette does.
    fuzzy: RefCell<Fuzzy>,
}

impl SchemaCompletions {
    pub fn new(
        engine: Engine,
        catalog: Arc<Catalog>,
        columns: ColumnCache,
        qualify: bool,
        alias: bool,
        workspace: WeakEntity<Workspace>,
    ) -> Self {
        Self {
            engine,
            catalog,
            columns,
            other: None,
            qualify,
            alias,
            workspace: Some(workspace),
            fuzzy: RefCell::new(Fuzzy::new()),
        }
    }

    /// This source over the columns of `database`, another one.
    pub fn over(&self, database: &str, columns: ColumnCache) -> Self {
        Self {
            engine: self.engine,
            catalog: self.catalog.clone(),
            columns,
            other: Some(database.to_string()),
            qualify: self.qualify,
            alias: self.alias,
            workspace: self.workspace.clone(),
            fuzzy: RefCell::new(Fuzzy::new()),
        }
    }

    /// The columns of a relation named anywhere in the catalog, as far as they
    /// are known, recording into `wanted` any this cache has never been asked
    /// for.
    ///
    /// Unqualified, so two schemas with a `users` each contribute both sets.
    /// Offering a column that turns out to belong to the other schema's table
    /// is a worse answer than offering nothing only if the user cannot see
    /// which — which is what `detail` is for.
    ///
    /// A name the catalog does not list is never recorded. The fetch would ask
    /// the server to describe something it has already said does not exist,
    /// once per keystroke, for as long as the typo is on screen.
    fn columns_of(&self, relation: &str, wanted: &mut Vec<(String, String)>) -> Vec<Candidate> {
        self.columns_of_except(relation, None, wanted)
    }

    /// [`Self::columns_of`], less the one relation `except` names, whose
    /// columns the caller has already offered.
    fn columns_of_except(
        &self,
        relation: &str,
        except: Option<&(String, String)>,
        wanted: &mut Wanted,
    ) -> Vec<Candidate> {
        let mut candidates = Vec::new();
        for schema in &self.catalog.schemas {
            for named in schema
                .relations
                .iter()
                .filter(|named| named.name.eq_ignore_ascii_case(relation))
            {
                let key = (schema.name.clone(), named.name.clone());
                if except != Some(&key) {
                    candidates.extend(self.columns_at(key, wanted));
                }
            }
        }
        candidates
    }

    /// The columns of exactly this schema's relation, for a caller that knows
    /// which one it means. Nothing for one the catalog does not list, for the
    /// reason [`Self::columns_of`] gives.
    fn columns_in(
        &self,
        (schema, relation): &(String, String),
        wanted: &mut Wanted,
    ) -> Vec<Candidate> {
        let listed = self.catalog.schemas.iter().any(|listed| {
            &listed.name == schema && listed.relations.iter().any(|named| &named.name == relation)
        });
        match listed {
            true => self.columns_at((schema.clone(), relation.clone()), wanted),
            false => Vec::new(),
        }
    }

    /// The columns held for one relation, recording it into `wanted` when
    /// they are not.
    ///
    /// Recorded once however often a statement names it: each entry is a
    /// describe on the wire, and a second would reset the first's count of
    /// failed attempts.
    fn columns_at(&self, key: (String, String), wanted: &mut Wanted) -> Vec<Candidate> {
        let relation = key.1.clone();
        self.described(key, wanted, |described| {
            described
                .columns
                .iter()
                .map(|column| {
                    Candidate::new(column, Some(relation.clone()), CompletionItemKind::FIELD)
                })
                .collect()
        })
        .unwrap_or_default()
    }

    /// What is held about one relation, read through `read`, recording it
    /// into `wanted` when nothing is.
    fn described<T>(
        &self,
        key: (String, String),
        wanted: &mut Wanted,
        read: impl FnOnce(&Described) -> T,
    ) -> Option<T> {
        let mut want = |key| {
            if !wanted.contains(&key) {
                wanted.push(key);
            }
        };
        match self.columns.borrow().get(&key) {
            Some(ColumnState::Loaded(described)) => return Some(read(described)),
            // Failed, but not yet often enough to give up on.
            Some(ColumnState::Failed(attempts)) if *attempts < FETCH_ATTEMPTS => want(key),
            // In flight, or asked for as often as it is going to be.
            Some(ColumnState::Loading(_) | ColumnState::Failed(_)) => {}
            None => want(key),
        }
        None
    }

    /// Whether the catalog's filter hides a relation called `name`.
    fn hides(&self, name: &str) -> bool {
        self.catalog
            .hidden_relations
            .values()
            .flatten()
            .any(|(hidden, _)| hidden.eq_ignore_ascii_case(name))
    }

    /// The catalog's own listing of a relation a foreign key names. A key
    /// that names no schema finds its relation when only one has that name.
    fn listed<'a>(
        &'a self,
        schema: &str,
        relation: &str,
        index: Option<&HashMap<String, Vec<CatalogName<'a>>>>,
    ) -> Option<CatalogName<'a>> {
        let matches = |name: &CatalogName<'_>| {
            (schema.is_empty() || name.schema == schema) && name.label == relation
        };
        if let Some(index) = index {
            let mut named = index.get(relation)?.iter().copied().filter(matches);
            let first = named.next()?;
            return named.next().is_none().then_some(first);
        }
        let mut named = self
            .relation_names((!schema.is_empty()).then_some(schema))
            .filter(matches);
        let first = named.next()?;
        named.next().is_none().then_some(first)
    }

    /// The catalog's relations a statement's source may be: one, unless it
    /// names no schema and several hold the name.
    fn named(&self, source: &Source) -> Vec<(String, String)> {
        self.catalog
            .schemas
            .iter()
            .filter(|schema| {
                source
                    .schema
                    .as_ref()
                    .is_none_or(|named| named.eq_ignore_ascii_case(&schema.name))
            })
            .flat_map(|schema| {
                schema
                    .relations
                    .iter()
                    .filter(|named| named.name.eq_ignore_ascii_case(&source.relation))
                    .map(|named| (schema.name.clone(), named.name.clone()))
            })
            .collect()
    }

    /// The relations a foreign key joins to the ones `head`, the statement up
    /// to the caret, already holds, in either direction.
    ///
    /// Not one the statement holds already: after `orders o JOIN order_items
    /// oi` every key between the two would offer the other one again. A key
    /// from a relation to itself is the exception, being the only way to ask
    /// for a self-join.
    fn joins(&self, head: &str, wanted: &mut Wanted) -> Vec<Join<'_>> {
        let code = code(head, self.engine);
        let ctes = ctes(&code);
        // A CTE hides the table it shares a name with, and has none of its
        // keys.
        let sources = sources(&spelled_out(&reach(&code, self.engine)), self.engine)
            .into_iter()
            .filter(|source| !source.unknown_columns)
            .filter(|source| {
                source.schema.is_some()
                    || !ctes
                        .iter()
                        .any(|cte| cte.eq_ignore_ascii_case(&source.relation))
            })
            .collect::<Vec<_>>();
        let held = |schema: &str, relation: &str| {
            sources.iter().any(|source| {
                source.relation.eq_ignore_ascii_case(relation)
                    && source
                        .schema
                        .as_ref()
                        .is_none_or(|named| named.eq_ignore_ascii_case(schema))
            })
        };
        let mut joins: Vec<Join<'_>> = Vec::new();
        for source in &sources {
            for key in self.named(source) {
                let found = self.described(key.clone(), wanted, |described| {
                    let mut found = foreign_keys(&described.foreign_keys);
                    found.extend(described.referenced_by.iter().map(|reference| {
                        (
                            (reference.schema.clone(), reference.table.clone()),
                            vec![(
                                reference.column.clone(),
                                reference.referenced_column.clone(),
                            )],
                        )
                    }));
                    found
                });
                let Some(found) = found else { continue };
                // A heavily referenced table can have thousands of joins.
                // Scan the catalog once for their names, keeping every hit
                // so an ambiguous unqualified reference is still refused.
                let index = (found.len() > 32).then(|| {
                    let mut index: HashMap<_, Vec<_>> = found
                        .iter()
                        .map(|((_, name), _)| (name.clone(), Vec::new()))
                        .collect();
                    for entry in self.relation_names(None) {
                        if let Some(names) = index.get_mut(entry.label) {
                            names.push(entry);
                        }
                    }
                    index
                });
                for ((schema, relation), columns) in found {
                    let Some(target) = self.listed(&schema, &relation, index.as_ref()) else {
                        continue;
                    };
                    if held(target.schema, target.label)
                        && (target.schema != key.0 || target.label != key.1)
                    {
                        continue;
                    }
                    let join = Join {
                        target,
                        onto: match &source.alias {
                            Some(alias) if source.quoted_alias => {
                                self.engine.quote_identifier(alias)
                            }
                            Some(alias) => alias.clone(),
                            None => catalog_identifier(self.engine, &key.1),
                        },
                        columns,
                    };
                    if !joins.contains(&join) {
                        joins.push(join);
                    }
                }
            }
        }
        joins
    }

    fn relation_names<'a>(&'a self, schema: Option<&str>) -> impl Iterator<Item = CatalogName<'a>> {
        self.catalog
            .schemas
            .iter()
            .filter(move |entry| schema.is_none_or(|name| entry.name.eq_ignore_ascii_case(name)))
            .flat_map(|entry| {
                entry.relations.iter().map(|relation| CatalogName {
                    label: &relation.name,
                    schema: &entry.name,
                    kind: relation_kind(relation.kind),
                })
            })
    }

    /// Only the best ordinary relations need aliases. Declared joins come
    /// from the full catalog because they outrank even an exact name match.
    fn aliased(
        &self,
        around: &Around,
        schema: Option<&str>,
        qualify: bool,
        query: &Query,
        scope: Option<&(String, String)>,
        wanted: &mut Wanted,
    ) -> Vec<Candidate> {
        let relations = catalog_matches(
            self.relation_names(schema),
            qualify,
            query,
            &mut self.fuzzy.borrow_mut(),
        );
        // A filter bar's scope is a relation the text never names, so there
        // is nothing an alias there could be used for.
        if !self.alias || scope.is_some() || !around.takes_alias() {
            return relations;
        }
        // Without the word being typed, which `FROM o` would otherwise bind
        // as a relation called `o` and cost `orders` its alias.
        let rest = spelled_out(&code(
            &format!("{} {}", around.head, around.tail),
            self.engine,
        ));
        let taken = sources(&rest, self.engine)
            .into_iter()
            .flat_map(|source| std::iter::once(source.relation).chain(source.alias))
            .collect::<Vec<_>>();
        let here = sources(
            &spelled_out(&reach(&code(around.head, self.engine), self.engine)),
            self.engine,
        );
        // A relation the statement already reaches into by name keeps it:
        // `SELECT orders.id FROM orders o` no longer has an `orders`.
        let words = tokens(&rest);
        let alias = |relation: &str| {
            let named = words.iter().any(|token| {
                token
                    .rsplit('.')
                    .nth(1)
                    .is_some_and(|qualifier| qualifier.eq_ignore_ascii_case(relation))
            });
            // Unless it is held already: a second `employees` beside the
            // first needs a name of its own.
            let held = here
                .iter()
                .any(|held| held.relation.eq_ignore_ascii_case(relation));
            (!named || held).then(|| alias_for(relation, &taken))
        };

        let mut candidates = Vec::new();
        if around.takes_condition() {
            for join in self.joins(around.head, wanted) {
                let relation = join.target;
                if schema.is_some_and(|name| !relation.schema.eq_ignore_ascii_case(name)) {
                    continue;
                };
                let alias = alias(relation.label);
                let name = alias
                    .clone()
                    .unwrap_or_else(|| catalog_identifier(self.engine, relation.label));
                let on = join
                    .columns
                    .iter()
                    .map(|(theirs, ours)| {
                        let theirs = catalog_identifier(self.engine, theirs);
                        let ours = catalog_identifier(self.engine, ours);
                        format!("{name}.{theirs} = {}.{ours}", join.onto)
                    })
                    .collect::<Vec<_>>()
                    .join(" AND ");
                candidates.push(Candidate {
                    alias,
                    on: Some(on),
                    ..relation.candidate(qualify)
                });
            }
        }
        candidates.extend(relations.into_iter().map(|relation| Candidate {
            alias: alias(&relation.label),
            ..relation
        }));
        candidates
    }

    fn schema_names(&self) -> Vec<Candidate> {
        self.catalog
            .schemas
            .iter()
            .map(|schema| Candidate::new(&schema.name, None, CompletionItemKind::MODULE))
            .collect()
    }

    /// What to offer, in preference order, before ranking narrows it.
    ///
    /// Order matters twice over: the scorer's ties are broken by it, and an
    /// empty query scores everything equally, so this order *is* the list the
    /// user sees after a `.`.
    fn candidates(
        &self,
        around: &Around,
        qualifier: Option<&str>,
        query: &Query,
        scope: Option<&(String, String)>,
        wanted: &mut Vec<(String, String)>,
    ) -> Vec<Candidate> {
        let before = around.before;
        if let Some(qualifier) = qualifier {
            // `x.` — `x` is an alias if the statement bound one, otherwise the
            // relation or schema it looks like. An alias wins: a query that
            // says `FROM orders o` has made `o` mean something here, and a
            // table elsewhere in the database called `o` has not.
            let sources = around.column_sources(self.engine);
            let bound = sources
                .iter()
                .find(|source| {
                    source
                        .alias
                        .as_deref()
                        .unwrap_or(&source.relation)
                        .eq_ignore_ascii_case(qualifier)
                })
                .or_else(|| {
                    sources
                        .iter()
                        .find(|source| source.relation.eq_ignore_ascii_case(qualifier))
                });
            let relation = match bound {
                // The alias still hides a real table or schema of that name.
                Some(source) if source.unknown_columns => return Vec::new(),
                Some(source) => source.relation.as_str(),
                None => qualifier,
            };
            let columns = self.columns_of(relation, wanted);
            if !columns.is_empty() {
                return columns;
            }
            // Nothing held for it yet, which may only mean a fetch that has not
            // landed. Offering the schema's relations is the right answer when
            // the qualifier is a schema, and harmless when it is not: an
            // unknown name matches nothing.
            return self.aliased(around, Some(qualifier), false, query, scope, wanted);
        }

        // Even when the qualifier cannot be read, never write a second one.
        let qualify = self.qualify && !before.ends_with('.');
        if expects_relation(before) {
            let mut candidates = self.aliased(around, None, qualify, query, scope, wanted);
            candidates.extend(self.schema_names());
            return candidates;
        }

        // Columns of the relations this statement actually names come first:
        // in a statement about `accounts`, `email` is a better guess than
        // every other `email` in the database, and than `EXISTS`. The scope's
        // columns lead them, as the relation the text is about without naming
        // it, and are not offered again when the text names it too.
        let mut candidates = scope
            .map(|scope| self.columns_in(scope, wanted))
            .unwrap_or_default();
        candidates.extend(
            around
                .column_sources(self.engine)
                .into_iter()
                .filter(|source| !source.unknown_columns)
                .map(|source| source.relation)
                .fold(Vec::new(), |mut relations, relation| {
                    if !relations.iter().any(|held| held == &relation) {
                        relations.push(relation);
                    }
                    relations
                })
                .iter()
                .flat_map(|relation| self.columns_of_except(relation, scope, wanted)),
        );

        // A keyword the dialect also has as a built-in (`NULL`, `COALESCE`) is
        // offered once, as the built-in, which knows how it is written.
        let builtins = self.engine.builtins();
        let definitions = if scope.is_none() {
            DEFINITION_WORDS
        } else {
            &[]
        };
        candidates.extend(
            KEYWORDS
                .iter()
                .chain(definitions)
                .filter(|keyword| {
                    !builtins
                        .iter()
                        .any(|builtin| builtin.name.eq_ignore_ascii_case(keyword))
                })
                .map(|keyword| Candidate::new(*keyword, None, CompletionItemKind::KEYWORD)),
        );
        let routines = self.catalog.schemas.iter().flat_map(|schema| {
            schema.routines.iter().map(|routine| CatalogName {
                label: &routine.name,
                schema: &schema.name,
                kind: CompletionItemKind::FUNCTION,
            })
        });
        candidates.extend(catalog_matches(
            self.relation_names(None),
            qualify,
            query,
            &mut self.fuzzy.borrow_mut(),
        ));
        candidates.extend(catalog_matches(
            routines,
            false,
            query,
            &mut self.fuzzy.borrow_mut(),
        ));
        // Last, so on a tie the user's own objects win and a dialect's long
        // list can't push them past the cap. Not after an unreadable
        // qualifier: `"o".date_trunc(` is never a call.
        if !before.ends_with('.') {
            candidates.extend(builtins.iter().map(Candidate::builtin));
        }
        candidates
    }

    /// The values of the enum column that the text over `gap` is compared with
    /// or assigned to, each spelled as a literal. Empty where no column is, or
    /// where it cannot be told which one: a wrong list is worse than none.
    fn values(
        &self,
        sql: &str,
        gap: Range<usize>,
        scope: Option<&(String, String)>,
        wanted: &mut Wanted,
    ) -> Vec<Candidate> {
        let Some(site) = value_site(self.engine, &code(&sql[..gap.start], self.engine)) else {
            return Vec::new();
        };
        // Read with a literal in the gap, as it will be: without one, or with
        // its quote still open, the statement may end anywhere.
        let filled = format!("{}''{}", &sql[..gap.start], &sql[gap.end..]);
        let statement = sql::Buffer::for_completion(self.engine, &filled)
            .statement_at(gap.start)
            .filter(|range| range.start <= gap.start && range.end >= gap.start + 2)
            .unwrap_or(0..filled.len());
        let head = code(&filled[statement.start..gap.start], self.engine);
        let tail = code(&filled[gap.start + 2..statement.end], self.engine);
        self.choices(&site, &head, &tail, scope, wanted)
            .unwrap_or_default()
            .iter()
            .map(|value| {
                Candidate::new(
                    self.engine.quote_literal(value),
                    Some(site.column.clone()),
                    CompletionItemKind::ENUM_MEMBER,
                )
            })
            .collect()
    }

    /// The values `site`'s column holds, found as the server finds the column:
    /// in the innermost query around the caret that has it.
    ///
    /// `None` when that is not certain. A source completion does not know, or
    /// has not been told the columns of yet, may be the one that has it, and
    /// two that do must agree on the values.
    fn choices(
        &self,
        site: &ValueSite,
        head: &str,
        tail: &str,
        scope: Option<&(String, String)>,
        wanted: &mut Wanted,
    ) -> Option<Vec<String>> {
        let whole = format!("{head} {tail}");
        let ctes = ctes(&whole);
        let mut levels = scopes(head, tail, self.engine)
            .iter()
            .map(|query| {
                let query = spelled_out(query);
                (sources(&query, self.engine), query)
            })
            .collect::<Vec<_>>();
        levels.extend(scope.map(|(schema, relation)| {
            let source = Source {
                database: None,
                schema: Some(schema.clone()),
                relation: relation.clone(),
                alias: None,
                quoted_alias: false,
                doubtful: false,
                unknown_columns: false,
            };
            (vec![source], String::new())
        }));
        // Written both ways, in quotes and without, a name may be two.
        let quoted = quoted_names(&whole);
        let both = |name: &str| {
            let times = quoted.iter().filter(|quoted| **quoted == name).count();
            let written = words(&whole).into_iter().map(|word| &whole[word]);
            times > 0 && written.filter(|word| *word == name).count() > times
        };

        let mut levels = levels.into_iter();
        while let Some((mut level, query)) = levels.next() {
            if let Some(qualifier) = &site.qualifier {
                let is = |name: &str| name.eq_ignore_ascii_case(qualifier);
                let aliased = |source: &Source| source.alias.as_deref().is_some_and(is);
                // Named more often than its tables account for, it may be an
                // alias `sources` missed. A source in a parenthesis may hold it
                // too.
                let tables = level
                    .iter()
                    .filter(|source| source.schema.is_none() && is(&source.relation));
                let missed = !level.is_empty()
                    && (tokens(&query).into_iter().filter(|token| is(token)).count()
                        > tables.count()
                        || level.iter().any(|source| {
                            source.relation.is_empty()
                                && source.database.is_none()
                                && source.alias.is_none()
                        }));
                // An alias hides the name it stands for.
                let bare = |source: &Source| {
                    (source.alias.is_none() || source.doubtful) && is(&source.relation)
                };
                let hidden = |table: &Source| {
                    level.iter().any(|source| {
                        aliased(source) && source.alias.as_ref() != Some(&table.relation)
                    })
                };
                // A table and another's alias, told apart by case.
                if site.schema.is_none()
                    && level
                        .iter()
                        .any(|source| !aliased(source) && bare(source) && hidden(source))
                {
                    return None;
                }
                match site.schema.is_none() && level.iter().any(aliased) {
                    true => level.retain(aliased),
                    // Two schemas may each have one of the name.
                    false => level.retain(|source| {
                        bare(source)
                            && site.schema.as_ref().is_none_or(|schema| {
                                source
                                    .schema
                                    .as_ref()
                                    .is_none_or(|named| named.eq_ignore_ascii_case(schema))
                            })
                    }),
                }
                if level.is_empty() {
                    match missed {
                        true => return None,
                        false => continue,
                    }
                }
                // An outer query's may be meant instead: where this one is no
                // table but a clause, or where the two differ in case or in
                // quotes, which the engines fold differently.
                let named = |source: &Source| match aliased(source) {
                    true => source.alias.clone().unwrap_or_default(),
                    false => source.relation.clone(),
                };
                let other = |inner: &Source, outer: &Source| {
                    let name = named(inner);
                    (inner.doubtful && !aliased(inner)) || name != named(outer) || both(&name)
                };
                let outer = levels.as_slice().iter().flat_map(|(level, _)| level);
                if outer
                    .filter(|outer| aliased(outer) || bare(outer))
                    .any(|outer| level.iter().any(|inner| other(inner, outer)))
                {
                    return None;
                }
            }
            let mut found: Option<Vec<String>> = None;
            let mut certain = true;
            let mut spelled = Vec::new();
            for source in &level {
                let is_cte = source.schema.is_none()
                    && ctes
                        .iter()
                        .any(|cte| cte.eq_ignore_ascii_case(&source.relation));
                // The columns are one database's, and say nothing of another's.
                let elsewhere = source.database.as_ref().is_some_and(|database| {
                    self.other
                        .as_ref()
                        .or(self.catalog.database.as_ref())
                        .is_none_or(|own| !own.eq_ignore_ascii_case(database))
                });
                // Without its schema a name may be a table the catalog does not
                // show: one its filter hides, or one only the other database
                // has.
                let unseen = source.schema.is_none()
                    && (self.other.is_some() || self.hides(&source.relation));
                let keys = match is_cte || elsewhere || unseen || source.unknown_columns {
                    true => Vec::new(),
                    false => self.named(source),
                };
                certain &= !keys.is_empty();
                for key in keys {
                    let mut several = false;
                    let held = self.described(key, wanted, |described| {
                        let mut columns = described
                            .columns
                            .iter()
                            .filter(|column| column.eq_ignore_ascii_case(&site.column));
                        let column = columns.next()?;
                        // Which of two that differ in case is meant is the
                        // server's to fold.
                        several = columns.next().is_some();
                        spelled.push(column.clone());
                        Some(described.choices.get(column).cloned().unwrap_or_default())
                    });
                    certain &= !several;
                    match held {
                        None => certain = false,
                        Some(None) => {}
                        Some(Some(choices)) => {
                            certain &= found.as_ref().is_none_or(|found| *found == choices);
                            found = Some(choices);
                        }
                    }
                }
            }
            if !certain {
                return None;
            }
            if site.qualifier.is_none() && !spelled.is_empty() {
                // One of an outer query's that differs in case may be meant.
                // One not known to have it is let pass: a CTE never is.
                let outer = levels.as_slice().iter().flat_map(|(level, _)| level);
                for key in outer.flat_map(|source| self.named(source)) {
                    let differs = self.described(key, wanted, |described| {
                        described.columns.iter().any(|column| {
                            column.eq_ignore_ascii_case(&site.column) && !spelled.contains(column)
                        })
                    });
                    if differs == Some(true) {
                        return None;
                    }
                }
            }
            if found.is_some() || site.qualifier.is_some() {
                return found;
            }
        }
        None
    }

    /// The values to put in place of the literal opened at `open`, around the
    /// caret at `offset`. Nothing where [`Self::values`] has none, and nothing
    /// where the literal's end is in doubt: the edit covers the literal whole,
    /// and a wrong end takes some of the statement with it.
    fn values_in_literal(
        &self,
        sql: &str,
        open: usize,
        offset: usize,
        scope: Option<&(String, String)>,
        wanted: &mut Wanted,
    ) -> (Range<usize>, Vec<Candidate>) {
        let (end, sure) = literal_extent(sql, open, offset, reads_escapes(sql, open, self.engine));
        let literal = open..end;
        let mut values = self.values(sql, literal.clone(), scope, wanted);
        // One that already is a value is whole, whatever it holds.
        if !sure
            && !values
                .iter()
                .any(|value| value.label == sql[literal.clone()])
        {
            values.clear();
        }
        (literal, values)
    }

    /// [`Self::candidates`] for a MongoDB buffer: what `mql::completing` says
    /// the word is, from the catalog and the field names sampled for the
    /// collection's structure.
    fn mongo_candidates(
        &self,
        text: &str,
        word: Range<usize>,
        scope: Option<&(String, String)>,
        wanted: &mut Wanted,
    ) -> Vec<Candidate> {
        fn methods(names: impl Iterator<Item = &'static str>) -> Vec<Candidate> {
            names
                .map(|name| Candidate::new(name, None, CompletionItemKind::METHOD))
                .collect()
        }
        match mql::completing(text, word.start) {
            None => Vec::new(),
            // `db.` already names the database a collection is in.
            Some(Completing::Database) => {
                let mut candidates = catalog_matches(
                    self.relation_names(None),
                    false,
                    &Query::new(&text[word]),
                    &mut self.fuzzy.borrow_mut(),
                );
                candidates.extend(methods(mql::DbMethod::ALL.iter().map(|m| m.name())));
                candidates
            }
            Some(Completing::Collection) => methods(mql::Method::ALL.iter().map(|m| m.name())),
            Some(Completing::Cursor) => methods(mql::CursorMethod::ALL.iter().map(|m| m.name())),
            // As in SQL, nothing typed is not a question.
            Some(Completing::Document { .. }) if word.is_empty() => Vec::new(),
            Some(Completing::Document { collection }) => {
                let mut candidates = match scope {
                    Some(scope) => self.columns_in(scope, wanted),
                    None => collection
                        .map(|collection| self.columns_of(&collection, wanted))
                        .unwrap_or_default(),
                };
                candidates.extend(
                    mql::OPERATORS.iter().map(|operator| {
                        Candidate::new(*operator, None, CompletionItemKind::OPERATOR)
                    }),
                );
                candidates
            }
        }
    }

    /// [`Self::items_in`] for an editor's text, asked by typing in it.
    #[cfg(test)]
    fn items(&self, sql: &str, offset: usize) -> (Vec<(Range<usize>, Candidate)>, Wanted) {
        self.items_in(sql, offset, None, CompletionTriggerKind::TRIGGER_CHARACTER)
    }

    /// The whole decision, from buffer text to the rows the popup shows.
    ///
    /// Separate from [`CompletionProvider::completions`] and taking `&str`
    /// rather than a `Rope` so the tests can reach it without a window.
    /// Returns the rows to show, and the relations whose columns are wanted and
    /// not yet held — which the caller fetches, because this one is `&self` and
    /// has no window to spawn from.
    ///
    /// `scope` is the `(schema, relation)` of text about one relation it does
    /// not name, whose columns are offered first.
    fn items_in(
        &self,
        sql: &str,
        offset: usize,
        scope: Option<&(String, String)>,
        trigger: CompletionTriggerKind,
    ) -> (Vec<(Range<usize>, Candidate)>, Wanted) {
        let mut wanted = Vec::new();
        let offset = offset.min(sql.len());
        if !sql.is_char_boundary(offset) {
            return (Vec::new(), wanted);
        }

        let word = word_before(sql, offset);
        match self.engine.syntax() {
            Syntax::Sql => {}
            Syntax::Redis => {
                let (word, candidates) = redis_candidates(sql, offset);
                let typed = Query::new(&sql[word.clone()]);
                let ranked = rank(candidates, &typed, &mut self.fuzzy.borrow_mut())
                    .into_iter()
                    .map(|candidate| (word.clone(), candidate))
                    .collect();
                return (ranked, wanted);
            }
            Syntax::Mongo => {
                let candidates = self.mongo_candidates(sql, word.clone(), scope, &mut wanted);
                let typed = Query::new(&sql[word.clone()]);
                let ranked = rank(candidates, &typed, &mut self.fuzzy.borrow_mut())
                    .into_iter()
                    .map(|candidate| (word.clone(), candidate))
                    .collect();
                return (ranked, wanted);
            }
        }
        // A dollar-quote delimiter is itself made of identifier bytes.
        let quotes = match enclosing(sql, offset, self.engine) {
            None => NameQuotes::Bare,
            Some(Enclosing::Name(quotes)) => quotes,
            Some(Enclosing::Silent) => return (Vec::new(), wanted),
            Some(Enclosing::Literal { open }) => {
                let (literal, values) =
                    self.values_in_literal(sql, open, offset, scope, &mut wanted);
                // The labels are spelled as literals, so what is typed of one
                // is matched as it is spelled, and as it stands: a value may
                // hold a `$` or a `!`, which the palette reads as an operator.
                let typed = Query::literal(&sql[open + 1..offset]);
                let ranked = rank(values, &typed, &mut self.fuzzy.borrow_mut())
                    .into_iter()
                    .map(|candidate| (literal.clone(), candidate))
                    .collect();
                return (ranked, wanted);
            }
        };

        // Straight behind a list's parenthesis or comma Enter breaks the line,
        // and a menu nobody asked for would take it for its first row.
        let breaks = trigger != CompletionTriggerKind::INVOKED
            && word.is_empty()
            && sql[..offset].ends_with(['(', ',']);
        let values = match !breaks
            && quotes == NameQuotes::Bare
            && room_for_value(&sql[offset..], self.engine)
        {
            true => self.values(sql, word.clone(), scope, &mut wanted),
            false => Vec::new(),
        };

        let prefix = &sql[word.clone()];
        let before = &sql[..word.start];
        let qualifier = match quotes {
            NameQuotes::Bare => before,
            _ => before.strip_suffix(['"', '`', '[']).unwrap_or(before),
        }
        .strip_suffix('.')
        .and_then(|before| name_before(self.engine, before))
        .map(|(_, name)| name);

        // Nothing typed and nothing to qualify is not a question. Opening the
        // whole catalog on every space would put a popup over the buffer for
        // most of the time anyone is writing in it. A column's values are few,
        // and wanted before the first letter of one is.
        if prefix.is_empty() && qualifier.is_none() && values.is_empty() {
            return (Vec::new(), wanted);
        }

        let statement = sql::Buffer::for_completion(self.engine, sql)
            .statement_at(offset)
            .filter(|range| range.contains(&word.start) || range.end >= word.start)
            .unwrap_or(0..sql.len());
        let around = Around {
            statement: &sql[statement.clone()],
            before: &sql[..word.start],
            head: &sql[statement.start.min(word.start)..word.start],
            tail: &sql[offset..statement.end.max(offset)],
        };

        let query = Query::new(prefix);
        let candidates = self.candidates(&around, qualifier.as_deref(), &query, scope, &mut wanted);
        let fuzzy = &mut self.fuzzy.borrow_mut();
        // The values lead, matched as they stand like those inside a literal.
        let mut ranked = rank(values, &Query::literal(prefix), fuzzy);
        ranked.extend(rank(candidates, &query, fuzzy));
        ranked.truncate(MAX_ITEMS);
        let ranked = ranked
            .into_iter()
            .map(|mut candidate| {
                if candidate.is_identifier() {
                    candidate.quotes = quotes;
                }
                (word.clone(), candidate)
            })
            .collect();
        (ranked, wanted)
    }
}

impl CompletionProvider for SchemaCompletions {
    /// Every edit asks, and [`SchemaCompletions::items_in`] decides.
    ///
    /// Answering `false` here would leave an open popup standing, because the
    /// input only reconsiders the menu when the provider is consulted. An
    /// empty answer from `completions` hides it, so there is one place that
    /// decides whether a popup belongs and it is the one that knows.
    fn is_completion_trigger(&self, _: usize, _: &str, _: &mut App) -> bool {
        true
    }

    fn completions(
        &self,
        text: &Rope,
        offset: usize,
        context: CompletionContext,
        _: &mut Window,
        cx: &mut App,
    ) -> Task<Result<CompletionResponse>> {
        // SQL can only complete an identifier, a dot or a column's value.
        // Anywhere else an empty response still dismisses the old menu,
        // without flattening a large rope or scanning for SQL literals.
        let offset = offset.min(text.len());
        if self.engine.syntax() == Syntax::Sql && !sql_completion_possible(text, offset) {
            return self.respond(text, Vec::new(), Vec::new(), cx);
        }
        let sql = std::borrow::Cow::from(text);
        let (items, wanted) = self.items_in(&sql, offset, None, context.trigger_kind);
        self.respond(text, items, wanted, cx)
    }
}

impl SchemaCompletions {
    /// As many of `wanted`, in order, as may be asked for alongside the
    /// fetches already in flight.
    fn admitted(&self, mut wanted: Wanted) -> Wanted {
        let in_flight = self
            .columns
            .borrow()
            .values()
            .filter(|state| matches!(state, ColumnState::Loading(_)))
            .count();
        wanted.truncate(FETCHES_IN_FLIGHT.saturating_sub(in_flight));
        wanted
    }

    /// Ask for the columns `items` wanted, and hand its rows to the popup as
    /// edits over `text`, the rope the ranges are offsets into.
    fn respond(
        &self,
        text: &Rope,
        items: Vec<(Range<usize>, Candidate)>,
        wanted: Wanted,
        cx: &mut App,
    ) -> Task<Result<CompletionResponse>> {
        // Marked before the request so a second keystroke arriving while the
        // first fetch is in flight does not ask again.
        for key in self.admitted(wanted) {
            let before = self.columns.borrow().get(&key).cloned();
            let attempts = match before {
                Some(ColumnState::Failed(attempts)) => attempts,
                _ => 0,
            };
            self.columns
                .borrow_mut()
                .insert(key.clone(), ColumnState::Loading(attempts));
            let asked = self.workspace.as_ref().is_some_and(|workspace| {
                let (schema, relation) = key.clone();
                workspace
                    .update(cx, |workspace, cx| {
                        workspace.load_completion_columns(schema, relation, cx)
                    })
                    .unwrap_or(false)
            });
            // A `Loading` nothing will answer would hold a place in flight
            // for the rest of the session.
            if !asked {
                let mut columns = self.columns.borrow_mut();
                match before {
                    Some(state) => columns.insert(key, state),
                    None => columns.remove(&key),
                };
            }
        }

        // The popup does not reopen by itself when a fetch lands: the input
        // reconsiders the menu on an edit and nothing else. The next keystroke
        // shows the columns, which for a name being typed is the very next one.
        let items = items
            .into_iter()
            .map(|(word, candidate)| CompletionItem {
                // The edit is given explicitly rather than left to the input's
                // own guess at where the word started. That guess is taken on
                // the first keystroke of a run and not revised, so a word typed
                // one character at a time replaces the wrong span -- and the
                // wrong span here is a corrupted statement.
                text_edit: Some(CompletionTextEdit::Edit(TextEdit {
                    range: lsp_types::Range {
                        start: text.offset_to_position(word.start),
                        end: text.offset_to_position(word.end),
                    },
                    new_text: candidate.written(self.engine),
                })),
                documentation: candidate.documentation(),
                label: format!("{}{}", candidate.label, candidate.aliasing()),
                detail: candidate.detail,
                kind: Some(candidate.kind),
                ..Default::default()
            })
            .collect::<Vec<_>>();

        Task::ready(Ok(CompletionResponse::Array(items)))
    }
}

/// The completion source for a raw filter bar on one relation's tab.
///
/// A raw filter is only a `WHERE`, so on its own it names no relation and
/// [`SchemaCompletions`] would have no columns to offer. The tab's relation is
/// handed over as the scope instead, and everything else -- the column fetch,
/// the keywords, the silence inside a literal -- is the query editor's own.
///
/// The relation is never written into the text the scan reads: a name holding
/// a `'`, a `--` or a space would read as a literal, a comment or two names,
/// and silence the completion it was there to feed.
pub struct FilterCompletions {
    schema: Rc<SchemaCompletions>,
    relation: (String, String),
    /// What the text is read behind. A MongoDB filter is a document, which
    /// the scan only reads as one inside a call.
    prefix: &'static str,
}

impl FilterCompletions {
    /// `None` on an engine whose raw filter the schema cannot complete: Redis's
    /// is a `MATCH` glob over key names.
    pub fn new(
        syntax: Syntax,
        schema: Rc<SchemaCompletions>,
        relation: (String, String),
    ) -> Option<Self> {
        let prefix = match syntax {
            Syntax::Sql => "",
            // As `mql::browse::raw_filter` wraps it.
            Syntax::Mongo => "db.c.find(\n",
            Syntax::Redis => return None,
        };
        Some(Self {
            schema,
            relation,
            prefix,
        })
    }

    /// [`SchemaCompletions::items_in`] for the bar's own text, with the ranges
    /// back in that text.
    fn items(
        &self,
        text: &str,
        offset: usize,
        trigger: CompletionTriggerKind,
    ) -> (Vec<(Range<usize>, Candidate)>, Wanted) {
        let shift = self.prefix.len();
        let (items, wanted) = self.schema.items_in(
            &format!("{}{text}", self.prefix),
            shift + offset,
            Some(&self.relation),
            trigger,
        );
        let items = items
            .into_iter()
            .filter(|(word, _)| word.start >= shift)
            // The bar shows one line, so a value with another would hide it.
            .filter(|(_, candidate)| !candidate.label.contains(['\n', '\r']))
            // Qualifying is an editor setting, and the bar is not the editor.
            .map(|(word, candidate)| {
                let candidate = Candidate {
                    qualified: false,
                    ..candidate
                };
                (word.start - shift..word.end - shift, candidate)
            })
            .collect();
        (items, wanted)
    }
}

impl CompletionProvider for FilterCompletions {
    /// For the reason [`SchemaCompletions`] gives.
    fn is_completion_trigger(&self, _: usize, _: &str, _: &mut App) -> bool {
        true
    }

    fn completions(
        &self,
        text: &Rope,
        offset: usize,
        context: CompletionContext,
        _: &mut Window,
        cx: &mut App,
    ) -> Task<Result<CompletionResponse>> {
        let sql = std::borrow::Cow::from(text);
        let (items, wanted) = self.items(&sql, offset, context.trigger_kind);
        self.schema.respond(text, items, wanted, cx)
    }
}

/// The completion source for a column's filter bar: the values of an enum
/// column, and nothing else, since the bar holds a value to compare against
/// rather than SQL. Written unquoted, as the bar quotes what it holds itself.
///
/// The bar is looked up when it asks, never copied here: its structure lands
/// after a restored bar is built, and a cancelled change puts back the column
/// and operator it had.
pub struct ValueCompletions {
    workspace: WeakEntity<Workspace>,
    tab: u64,
    input: EntityId,
    /// Whether the last edit only took text away, which the request that
    /// follows it does not say.
    deleted: Cell<bool>,
}

/// What a bar's values are being offered for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Asked {
    Invoked,
    /// A column or an operator was picked over an empty box.
    Picked,
    Typed,
    Deleted,
}

impl ValueCompletions {
    /// For the bar of object tab `tab` whose value box is `input`.
    pub fn new(workspace: WeakEntity<Workspace>, tab: u64, input: EntityId) -> Self {
        Self {
            workspace,
            tab,
            input,
            deleted: Cell::new(false),
        }
    }
}

impl CompletionProvider for ValueCompletions {
    /// For the reason [`SchemaCompletions`] gives.
    fn is_completion_trigger(&self, _: usize, new_text: &str, _: &mut App) -> bool {
        self.deleted.set(new_text.is_empty());
        true
    }

    fn completions(
        &self,
        text: &Rope,
        offset: usize,
        context: CompletionContext,
        _: &mut Window,
        cx: &mut App,
    ) -> Task<Result<CompletionResponse>> {
        let asked = match context.trigger_kind == CompletionTriggerKind::INVOKED {
            true => Asked::Invoked,
            false if self.deleted.get() => Asked::Deleted,
            false => Asked::Typed,
        };
        let workspace = self.workspace.upgrade();
        let held = text.to_string();
        let items = workspace
            .as_ref()
            .and_then(|workspace| workspace.read(cx).filter_choices(self.tab, self.input))
            .and_then(|(operator, choices)| value_items(choices, operator, &held, offset, asked))
            .map(|(span, values)| {
                let typed = &held[span.clone()];
                let range = lsp_types::Range {
                    start: text.offset_to_position(span.start),
                    end: text.offset_to_position(span.end),
                };
                values
                    .into_iter()
                    .map(|value| CompletionItem {
                        // Explicit, for the reason `SchemaCompletions::respond` gives.
                        text_edit: Some(CompletionTextEdit::Edit(TextEdit {
                            range,
                            new_text: value.to_string(),
                        })),
                        // What the popup paints as matched. Left out, it is as
                        // much of the label as was typed since it opened, the
                        // list's earlier items included.
                        filter_text: Some(typed_prefix(value, typed).to_string()),
                        label: value.to_string(),
                        kind: Some(CompletionItemKind::ENUM_MEMBER),
                        ..Default::default()
                    })
                    .collect()
            })
            .unwrap_or_default();
        Task::ready(Ok(CompletionResponse::Array(items)))
    }
}

/// Whether an empty box shows its values as the user picks a column of
/// `choices`, or `operator` over one.
pub fn offers_on_pick(choices: &[String], operator: Operator) -> bool {
    value_items(choices, operator, "", 0, Asked::Picked)
        .is_some_and(|(_, offered)| !offered.is_empty())
}

/// The start of `value` that `typed` spells, in any case; empty where the
/// match lies elsewhere.
fn typed_prefix<'a>(value: &'a str, typed: &str) -> &'a str {
    value
        .get(..typed.len())
        .filter(|start| start.eq_ignore_ascii_case(typed))
        .unwrap_or_default()
}

/// The span of a bar's `text` a pick replaces and the `choices` offered for
/// it, best first: the whole box, or under `IN` the item at `offset`, less the
/// values the other items name. `None` where the operator compares against no
/// one value of the column (an order, a range, a pattern).
///
/// Enter goes to an open popup before it applies the bar, so unless the user
/// invoked it, none opens where Enter has something to apply already: an
/// emptied box, which clears the filter, an item deleted from a list, which
/// the popup would offer straight back, an item that is a value as it stands,
/// and any text under a substring operator, where part of a value is the point.
fn value_items<'a>(
    choices: &'a [String],
    operator: Operator,
    text: &str,
    offset: usize,
    asked: Asked,
) -> Option<(Range<usize>, Vec<&'a str>)> {
    let list = match operator {
        Operator::Equals | Operator::NotEquals => false,
        Operator::Contains | Operator::NotContains | Operator::StartsWith | Operator::EndsWith => {
            if asked != Asked::Invoked {
                return None;
            }
            false
        }
        Operator::InList | Operator::NotInList => true,
        Operator::Greater
        | Operator::GreaterOrEqual
        | Operator::Less
        | Operator::LessOrEqual
        | Operator::IsNull
        | Operator::IsNotNull
        | Operator::IsEmpty
        | Operator::IsNotEmpty
        | Operator::Between
        | Operator::Regex => return None,
    };
    let (start, end) = match list {
        true => (
            text[..offset].rfind(',').map_or(0, |comma| comma + 1),
            text[offset..]
                .find(',')
                .map_or(text.len(), |comma| offset + comma),
        ),
        false => (0, text.len()),
    };
    let item = text[start..end].trim();
    let whole = !item.is_empty() && choices.iter().any(|choice| choice == item);
    let emptied = text.trim().is_empty() || (asked == Asked::Deleted && item.is_empty());
    if matches!(asked, Asked::Typed | Asked::Deleted) && (whole || emptied) {
        return None;
    }
    let others: Vec<&str> = match list {
        true => text[..start]
            .split(',')
            .chain(text[end..].split(','))
            .map(str::trim)
            .collect(),
        false => Vec::new(),
    };
    // The bar trims what it holds, shows one line of it and, as a list,
    // splits on commas, so a value any of those would change or hide cannot
    // be written in it.
    let writable = |choice: &str| {
        !choice.is_empty()
            && choice.trim() == choice
            && !choice.contains(['\n', '\r'])
            && !(list && choice.contains(','))
    };
    let offered = Fuzzy::new()
        .rank(
            &Query::literal(item),
            choices
                .iter()
                .map(String::as_str)
                .filter(|choice| writable(choice) && !others.contains(choice)),
            |choice| choice,
            |_| &[],
        )
        .into_iter()
        .map(|(choice, _)| choice)
        .collect();
    // The space after a comma stays where the user typed it.
    let start = end - text[start..end].trim_start().len();
    Some((start..start + item.len(), offered))
}

/// Ctrl-click (Cmd-click on macOS) on a relation's name in a query buffer. It
/// is the editor's own Go to Definition, which underlines the name while the
/// modifier is held and takes the click, answered from the catalog the
/// explorer lists with a link [`show_relation`] opens. Nothing here runs SQL
/// or edits the buffer.
///
/// Reads the profile when asked rather than holding a snapshot, so an
/// unqualified name resolves in the schema the session is in now.
pub struct RelationLinks {
    profile: String,
    workspace: WeakEntity<Workspace>,
}

impl RelationLinks {
    pub fn new(profile: String, workspace: WeakEntity<Workspace>) -> Self {
        Self { profile, workspace }
    }
}

impl DefinitionProvider for RelationLinks {
    fn definitions(
        &self,
        text: &Rope,
        offset: usize,
        _: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Vec<LocationLink>>> {
        let link = self
            .workspace
            .upgrade()
            .and_then(|workspace| relation_link(workspace.read(cx), &self.profile, text, offset));
        Task::ready(Ok(link.into_iter().collect()))
    }
}

fn relation_link(
    workspace: &Workspace,
    id: &str,
    text: &Rope,
    offset: usize,
) -> Option<LocationLink> {
    let profile = workspace.profile()?;
    let (catalog, binding) = workspace.linked_catalog(id)?;
    let buffer = text.to_string();
    let (range, parts) = sql::name_at(profile.config.engine(), &buffer, offset)?;
    let schema_in = match binding {
        Some(binding) if profile.config.target().catalog_lists_databases() => {
            Some(binding.database.clone())
        }
        Some(binding) => binding.schema.clone(),
        None => profile.schema_in(),
    };
    let (schema, relation) = relation_named(catalog, &parts, schema_in.as_deref())?;
    Some(LocationLink {
        origin_selection_range: Some(lsp_types::Range {
            start: text.offset_to_position(range.start),
            end: text.offset_to_position(range.end),
        }),
        target_uri: relation_uri(range, &schema.name, &relation.name)?,
        target_range: lsp_types::Range::default(),
        target_selection_range: lsp_types::Range::default(),
    })
}

/// Opens the relation a [`RelationLinks`] link names, as the explorer opens
/// one, on `profile`.
pub fn show_relation(
    profile: String,
    query: u64,
    workspace: WeakEntity<Workspace>,
) -> ShowDocumentHandler {
    Rc::new(
        move |params: &ShowDocumentParams, window: &mut Window, cx: &mut App| {
            let Some((start, schema, name)) = relation_of(&params.uri) else {
                return false;
            };
            let uri = params.uri.clone();
            let (profile, workspace) = (profile.clone(), workspace.clone());
            // The editor is mid-update here, and opening a tab reads it.
            window.defer(cx, move |window, cx| {
                workspace
                    .update(cx, |workspace, cx| {
                        // An edit may leave the editor's cached hover link in
                        // place. Its full range and target must still agree.
                        let current = workspace
                            .profile()
                            .and_then(|front| front.session.active_query_tab())
                            .filter(|tab| tab.id == query)
                            .and_then(|tab| {
                                relation_link(
                                    workspace,
                                    &profile,
                                    tab.editor.read(cx).text(),
                                    start,
                                )
                            });
                        if current.is_some_and(|link| link.target_uri == uri) {
                            workspace
                                .open_relation_named(&profile, query, &schema, &name, window, cx)
                        }
                    })
                    .ok();
            });
            true
        },
    )
}

/// The scheme and path a [`RelationLinks`] link starts with. Names are hex so
/// that any a server allows survives the URI's grammar.
const RELATION_LINK: &str = "dbdelve:relation/";

fn relation_uri(range: Range<usize>, schema: &str, name: &str) -> Option<lsp_types::Uri> {
    let link = format!(
        "{RELATION_LINK}{}/{}/{}/{}",
        range.start,
        range.end,
        hex::encode(schema),
        hex::encode(name)
    );
    link.parse().ok()
}

fn relation_of(uri: &lsp_types::Uri) -> Option<(usize, String, String)> {
    let (start, rest) = uri.as_str().strip_prefix(RELATION_LINK)?.split_once('/')?;
    let (_, names) = rest.split_once('/')?;
    let (schema, name) = names.split_once('/')?;
    let text = |encoded: &str| String::from_utf8(hex::decode(encoded).ok()?).ok();
    Some((start.parse().ok()?, text(schema)?, text(name)?))
}

/// The relation a dotted name names, as the catalog lists it: `schema.name`,
/// or a bare `name` wherever it is listed. A quoted part matches exactly and a
/// bare one in any case, since an engine folds a bare name one way or the
/// other. Where several match, the one in `schema_in`, the session's schema,
/// and then the one spelled exactly; where that still leaves several, none,
/// rather than a guess at which was meant.
///
/// ponytail: a name qualified by its database as well (`db.schema.name`)
/// names nothing; the upgrade is matching its first part to
/// [`Catalog::database`].
fn relation_named<'a>(
    catalog: &'a Catalog,
    parts: &[sql::NamePart],
    schema_in: Option<&str>,
) -> Option<(&'a Schema, &'a Relation)> {
    let matches = |part: &sql::NamePart, name: &str| match part.quoted {
        true => part.value == name,
        false => part.value.eq_ignore_ascii_case(name),
    };
    let (schema, name) = match parts {
        [name] => (None, name),
        [schema, name] => (Some(schema), name),
        _ => return None,
    };
    let found = catalog
        .schemas
        .iter()
        .filter(|listed| schema.is_none_or(|schema| matches(schema, &listed.name)))
        .flat_map(|listed| {
            listed
                .relations
                .iter()
                .filter(|relation| matches(name, &relation.name))
                .map(move |relation| (listed, relation))
        })
        .collect::<Vec<_>>();
    let rank = |(listed, relation): &(&Schema, &Relation)| {
        let exact = relation.name == name.value;
        (Some(listed.name.as_str()) == schema_in, exact)
    };
    let best = found.iter().map(rank).max()?;
    let mut top = found.into_iter().filter(|found| rank(found) == best);
    match (top.next(), top.next()) {
        (Some(only), None) => Some(only),
        _ => None,
    }
}

/// Close `editor`'s completion menu once the caret is past the literal it is
/// for.
///
/// Typing the closing quote over the one the editor wrote by itself moves the
/// caret and edits nothing, so the input asks no provider and leaves the menu
/// standing: the next Enter would replace the finished literal instead of
/// breaking the line or applying the filter.
pub fn close_past_literal(editor: &Entity<EditorState>, cx: &mut Context<Workspace>) {
    cx.observe(editor, |workspace, editor, cx| {
        let state = editor.read(cx);
        let menu = state.completion_menu_state();
        let Some(CompletionTextEdit::Edit(edit)) = menu
            .items
            .first()
            .filter(|_| menu.open)
            .and_then(|item| item.text_edit.as_ref())
        else {
            return;
        };
        let text = state.text();
        let (start, caret) = (text.position_to_offset(&edit.range.start), state.cursor());
        // Asked each time, since editing a connection can change its engine
        // under an open editor.
        let escapes = workspace.engine().backslash_escapes();
        // Read to its end, since the quote before the caret may be the first
        // half of a doubled one.
        let past = caret > start
            && caret >= text.position_to_offset(&edit.range.end)
            && text.char_at(start) == Some('\'')
            && literal_end(&text.slice(start..text.len()).to_string(), 0, escapes)
                == Some(caret - start);
        if past {
            editor.update(cx, |editor, cx| editor.dismiss_completion_overlay(cx));
        }
    })
    .detach();
}

fn relation_kind(kind: RelationKind) -> CompletionItemKind {
    match kind {
        RelationKind::Table
        | RelationKind::PartitionedTable
        | RelationKind::ForeignTable
        | RelationKind::Dictionary => CompletionItemKind::STRUCT,
        RelationKind::View | RelationKind::MaterializedView => CompletionItemKind::INTERFACE,
    }
}

/// Borrow names while matching. The catalog may hold tens of thousands
/// of relations, but the popup will never use more than MAX_ITEMS of them.
#[derive(Clone, Copy, PartialEq, Eq)]
struct CatalogName<'a> {
    label: &'a str,
    schema: &'a str,
    kind: CompletionItemKind,
}

impl CatalogName<'_> {
    fn candidate(self, qualify: bool) -> Candidate {
        Candidate::new(self.label, Some(self.schema.to_owned()), self.kind).qualified(qualify)
    }
}

fn catalog_matches<'a>(
    names: impl Iterator<Item = CatalogName<'a>>,
    qualify: bool,
    query: &Query,
    fuzzy: &mut Fuzzy,
) -> Vec<Candidate> {
    if query.is_empty() {
        return names
            .take(MAX_ITEMS)
            .map(|name| name.candidate(qualify))
            .collect();
    }
    let mut best: Vec<(u32, CatalogName)> = Vec::new();
    for name in names {
        let Some(score) = fuzzy.score(query, name.label) else {
            continue;
        };
        if best.len() == MAX_ITEMS {
            if score <= best[MAX_ITEMS - 1].0 {
                continue;
            }
            best.pop();
        }
        // Insert after equal scores to preserve catalog order. The final
        // rank merges these with columns, keywords and declared joins.
        let at = best.partition_point(|(other, _)| *other >= score);
        best.insert(at, (score, name));
    }
    best.into_iter()
        .map(|(_, name)| name.candidate(qualify))
        .collect()
}

/// Score every candidate against what has been typed, best first.
///
/// The same matcher the palette uses, for the same reason: a fuzzy match is
/// what people expect from a list that narrows as they type.
///
/// Not [`Fuzzy::rank`]: that gives a tie to the shorter label, and here a tie
/// keeps the order [`SchemaCompletions::candidates`] built, which puts the
/// statement's own columns ahead of keywords.
fn rank(candidates: Vec<Candidate>, query: &Query, fuzzy: &mut Fuzzy) -> Vec<Candidate> {
    let mut scored = candidates
        .into_iter()
        .filter_map(|candidate| Some((fuzzy.score(query, &candidate.label)?, candidate)))
        .collect::<Vec<_>>();
    // A join the schema declares leads whatever its score: it has matched
    // what was typed like every other row, and there are only ever a few. So
    // does a value of the column being compared.
    scored.sort_by_key(|(score, candidate)| {
        let leads = candidate.on.is_some() || candidate.kind == CompletionItemKind::ENUM_MEMBER;
        std::cmp::Reverse((leads, *score))
    });
    scored.truncate(MAX_ITEMS);
    scored.into_iter().map(|(_, candidate)| candidate).collect()
}

/// Whether anything can be offered at `offset`, told from the few bytes before
/// it: a name or a dot, what a column's value follows, or a quote on the same
/// line, inside which a value holds any character.
fn sql_completion_possible(text: &Rope, offset: usize) -> bool {
    let before = || (0..offset).rev().map(|at| text.byte(at));
    before()
        .next()
        .is_some_and(|last| last == b'.' || is_ident_byte(last))
        || before()
            .find(|byte| !byte.is_ascii_whitespace())
            .is_some_and(|last| b"=>(,".contains(&last))
        || before()
            .take_while(|byte| *byte != b'\n')
            .any(|byte| byte == b'\'')
}

fn is_ident_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$'
}

/// The command name being typed, when the caret is in the first word of its
/// line, and every name to rank against it. A name may hold a dot
/// (`FT.CREATE`), which `word_before` would cut at.
fn redis_candidates(text: &str, offset: usize) -> (Range<usize>, Vec<Candidate>) {
    let line = text[..offset].rfind('\n').map_or(0, |newline| newline + 1);
    let typed = &text[line..offset];
    let start = line + typed.len() - typed.trim_start().len();
    let word = start..offset;
    let first_word = !text[word.clone()].contains(char::is_whitespace);
    if !first_word || text[word.clone()].starts_with('#') || word.is_empty() {
        return (word, Vec::new());
    }
    let candidates = redis_cmd::names()
        .map(|(name, tag)| {
            Candidate::new(name, tag.map(String::from), CompletionItemKind::FUNCTION)
        })
        .collect();
    (word, candidates)
}

/// The identifier being typed, as a range ending at the cursor. Empty when the
/// cursor does not follow one.
///
/// Byte-wise, and safe to be: every byte of a multi-byte character is `>= 0x80`
/// and no ASCII test matches one, so a scan can never stop mid-character.
fn word_before(sql: &str, offset: usize) -> Range<usize> {
    let bytes = sql.as_bytes();
    let mut start = offset;
    while start > 0 && is_ident_byte(bytes[start - 1]) {
        start -= 1;
    }
    start..offset
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NameQuotes {
    Bare,
    /// The closing delimiter to supply after the name.
    Open(char),
    /// The closing delimiter already in the buffer.
    Paired(char),
}

/// What a caret inside no code is inside of.
#[derive(Debug, PartialEq, Eq)]
enum Enclosing {
    /// A string literal, and where its quote opens.
    Literal { open: usize },
    /// A quoted name, in which a name is completed and no value.
    Name(NameQuotes),
    /// A comment, or a string no value is completed in.
    Silent,
}

/// The string literal or comment `at` falls inside, if it does.
///
/// The one thing a keyword scan cannot get right by itself, and the one place
/// a wrong completion does real damage: accepting a row inside a literal
/// rewrites data rather than a query.
///
/// Double quotes count only where the engine reads a string in them: elsewhere
/// they hold a name, where completing is exactly right.
fn enclosing(sql: &str, at: usize, engine: Engine) -> Option<Enclosing> {
    let spec = &engine.spec().sql;
    let bytes = sql.as_bytes();
    let at = at.min(bytes.len());
    let mut index = 0;

    while index < at {
        match bytes[index] {
            b'$' if let Some(tag) = dollar_delimiter(sql, index, engine) => {
                if let Some(end) = dollar_end(sql, index, tag).filter(|end| *end <= at) {
                    index = end;
                } else if routine_body(&code(&sql[..index], engine), engine) {
                    // Keep name completion inside a routine. `code` still
                    // shields the body from the outer statement's enum lookup.
                    index += tag.len();
                } else {
                    return Some(Enclosing::Silent);
                }
            }
            b'\'' => match string_end(sql, index, engine) {
                Some(end) if end <= at => index = end,
                _ if delimiter(sql, index, engine).is_some() => return Some(Enclosing::Silent),
                _ => return Some(Enclosing::Literal { open: index }),
            },
            b'"' if spec.double_quoted_strings => match string_end(sql, index, engine) {
                Some(end) if end <= at => index = end,
                _ => return Some(Enclosing::Silent),
            },
            b'[' if spec.bracketed_names() => match bracket_end(sql, index) {
                Some(end) if end <= at => index = end,
                Some(_) => return Some(Enclosing::Name(NameQuotes::Paired(']'))),
                None => return Some(Enclosing::Name(NameQuotes::Open(']'))),
            },
            b'"' | b'`' => match name_end(sql, index, engine) {
                Some(end) if end <= at => index = end,
                // What opens a literal or a comment says this quote is a stray
                // one, paired with the next name's.
                Some(_)
                    if !["'", "--", "/*", "#"]
                        .iter()
                        .any(|opener| sql[index..at].contains(opener)) =>
                {
                    return Some(Enclosing::Name(NameQuotes::Paired(bytes[index] as char)));
                }
                // Only the forward scan can tell an unmatched opener from
                // the closing delimiter of the preceding name.
                None if index + 1 < at
                    && name_start(&sql[..index]) == index
                    && sql[index + 1..at].bytes().all(is_ident_byte) =>
                {
                    return Some(Enclosing::Name(NameQuotes::Open(bytes[index] as char)));
                }
                _ => index += 1,
            },
            _ if spec.opens_line_comment(&bytes[index..]) => {
                let end = sql[index..]
                    .find('\n')
                    .map_or(bytes.len(), |offset| index + offset);
                if at <= end {
                    return Some(Enclosing::Silent);
                }
                index = end + 1;
            }
            b'/' if bytes.get(index + 1) == Some(&b'*') => match comment_end(sql, index, engine) {
                Some(end) if end <= at => index = end,
                _ => return Some(Enclosing::Silent),
            },
            _ => index += 1,
        }
    }

    None
}

/// Read the end of an already cleaned prefix. Comments may separate any
/// of the words, and `code` leaves a single-quoted language name as `''`.
fn routine_body(prefix: &str, engine: Engine) -> bool {
    let prefix = prefix.trim_end();
    if without_word(prefix, "as").is_some() || without_word(prefix, "do").is_some() {
        return true;
    }
    prefix
        .strip_suffix("''")
        .or_else(|| name_before(engine, prefix).map(|(before, _)| before))
        .and_then(|before| without_word(before, "language"))
        .and_then(|before| without_word(before, "do"))
        .is_some()
}

/// A tag follows identifier rules, except that it cannot contain a dollar
/// sign. In particular, neither `$1` nor the end of `price$usd$` opens one.
fn dollar_delimiter(sql: &str, open: usize, engine: Engine) -> Option<&str> {
    let ident = |byte: u8| is_ident_byte(byte) || !byte.is_ascii();
    if open > 0 && ident(sql.as_bytes()[open - 1]) {
        return None;
    }
    let rest = &sql[open + 1..];
    let end = rest.bytes().position(|b| b == b'$' || !ident(b))?;
    if rest.as_bytes()[end] != b'$'
        || rest.as_bytes()[0].is_ascii_digit()
        || !engine.spec().sql.dollar_quotes(end != 0)
    {
        return None;
    }
    Some(&sql[open..open + end + 2])
}

fn dollar_end(sql: &str, open: usize, tag: &str) -> Option<usize> {
    let start = open + tag.len();
    sql[start..].find(tag).map(|at| start + at + tag.len())
}

/// Past the end of the block comment opened at `open`, or `None` when nothing
/// ends it.
fn comment_end(sql: &str, open: usize, engine: Engine) -> Option<usize> {
    sql::block_comment_end(sql, open, engine.spec().sql.nested_comments)
}

/// Whether a backslash escapes in the literal opened at `open`.
fn reads_escapes(sql: &str, open: usize, engine: Engine) -> bool {
    let prefixed = |letter| literal_prefix(sql, open).eq_ignore_ascii_case(letter);
    match engine.spec().sql.string_prefix {
        StringPrefix::Escape if prefixed("e") => true,
        StringPrefix::Raw if prefixed("r") => false,
        _ => engine.backslash_escapes(),
    }
}

/// The word right before the quote at `open`.
fn literal_prefix(sql: &str, open: usize) -> &str {
    &sql[name_start(&sql[..open])..open]
}

/// The delimiter that ends the literal opened at `open`, where one it names
/// itself does, as in Oracle's `q'[it's]'`.
fn delimiter(sql: &str, open: usize, engine: Engine) -> Option<char> {
    let prefix = literal_prefix(sql, open);
    let named = engine.spec().sql.string_prefix == StringPrefix::Delimited
        && ["q", "nq"].iter().any(|q| prefix.eq_ignore_ascii_case(q));
    match sql[open + 1..].chars().next().filter(|_| named)? {
        '[' => Some(']'),
        '(' => Some(')'),
        '{' => Some('}'),
        '<' => Some('>'),
        other => Some(other),
    }
}

/// [`literal_end`] for a string, by the rules its prefix sets on `engine`.
fn string_end(sql: &str, open: usize, engine: Engine) -> Option<usize> {
    let Some(delimiter) = delimiter(sql, open, engine) else {
        return literal_end(sql, open, reads_escapes(sql, open, engine));
    };
    let text = open + 1 + sql[open + 1..].chars().next()?.len_utf8();
    let close = format!("{delimiter}'");
    sql[text..]
        .find(&close)
        .map(|offset| text + offset + close.len())
}

/// A doubled closing bracket belongs to the identifier, as in `[a]]--b]`.
fn bracket_end(sql: &str, open: usize) -> Option<usize> {
    let mut index = open + 1;
    loop {
        let end = index + sql[index..].find(']')? + 1;
        if sql.as_bytes().get(end) != Some(&b']') {
            return Some(end);
        }
        index = end + 1;
    }
}

/// Past the quote that closes the name opened at `open`, in which a `#`, a `--`
/// or another quote is the name's own. `None` for a stray quote, which must not
/// take what is behind it for a name: one nothing closes on its line, or one
/// right behind a word, as in SQL Server's `[5" pipe]`.
fn name_end(sql: &str, open: usize, engine: Engine) -> Option<usize> {
    let word = &sql[name_start(&sql[..open])..open];
    if !word.is_empty() && !is_keyword(word) {
        return None;
    }
    let escapes = engine.spec().sql.identifier_backslash_escapes;
    literal_end(sql, open, escapes).filter(|end| !sql[open..*end].contains('\n'))
}

/// Past the quote that closes the literal opened at `open`, or `None` when
/// nothing does. A doubled quote is one of the text's own, and so, where the
/// engine `escapes`, is one behind a backslash.
fn literal_end(sql: &str, open: usize, escapes: bool) -> Option<usize> {
    let bytes = sql.as_bytes();
    let quote = bytes[open];
    let mut index = open + 1;
    loop {
        index += match bytes.get(index)? {
            b'\\' if escapes => 2,
            byte if *byte == quote && bytes.get(index + 1) == Some(&quote) => 2,
            byte if *byte == quote => return Some(index + 1),
            _ => 1,
        };
    }
}

/// Where the literal opened at `open` ends, for a caret at `offset` inside it,
/// and whether that is sure.
///
/// The next quote is not always its own: in `status = 'dr AND name = 'x'` it
/// opens another literal. So it is taken for another's opening one when what
/// follows it could not follow a literal, as in `IN ('dr'open')`, and for the
/// closing one when no more than the rest of a word stands before it. In
/// between there is no telling, nor where a keyword stands right behind the
/// quote (`'dr 'AND`), or nothing before it calls for a literal.
/// A literal nothing closes ends with the word the caret is in, unless a quote
/// is next, which would double the one that closes the value.
fn literal_extent(sql: &str, open: usize, offset: usize, escapes: bool) -> (usize, bool) {
    let rest = &sql[offset..];
    let word = rest
        .find(|c: char| !(c.is_alphanumeric() || c == '_'))
        .unwrap_or(rest.len());
    let unclosed = (offset + word, !rest[word..].starts_with('\''));
    let Some(end) = literal_end(sql, open, escapes) else {
        return unclosed;
    };
    let follows = |c: char| c.is_whitespace() || "),;:=<>!|+-*/".contains(c);
    match sql[end..].chars().next().is_none_or(follows) {
        true => (end, end == offset + word + 1),
        false => {
            let (word_end, sure) = unclosed;
            let before = sql[word_end..end - 1].trim_end();
            let calls = before.ends_with(|c: char| "(,[=<>|+-*/%:".contains(c))
                || is_keyword(&before[name_start(before)..]);
            let behind = &sql[end..];
            let next = behind
                .find(|c: char| !(c.is_alphanumeric() || c == '_'))
                .unwrap_or(behind.len());
            (word_end, sure && calls && !is_keyword(&behind[..next]))
        }
    }
}

/// The first word past whitespace and comments, and what follows it. At
/// punctuation the word is empty and the punctuation stays in the tail.
fn next_word(mut rest: &str, engine: Engine) -> Option<(&str, &str)> {
    loop {
        rest = rest.trim_start();
        if rest.starts_with("/*") {
            rest = &rest[comment_end(rest, 0, engine)?..];
        } else if engine.spec().sql.opens_line_comment(rest.as_bytes()) {
            rest = rest.split_once('\n').map_or("", |(_, tail)| tail);
        } else {
            let end = rest
                .bytes()
                .position(|b| b.is_ascii() && !is_ident_byte(b))
                .unwrap_or(rest.len());
            return Some(rest.split_at(end));
        }
    }
}

/// Read past a format or setting name, which may itself be a keyword
/// (FORMAT Null, FORMAT Values) or a quoted identifier.
fn after_option_name(rest: &str, engine: Engine) -> Option<(&str, &str)> {
    let (name, mut tail) = next_word(rest, engine)?;
    if name.is_empty() && tail.starts_with(['`', '"']) {
        tail = &tail[name_end(tail, 0, engine)?..];
    } else if !name.starts_with(|c: char| c.is_alphabetic() || c == '_') {
        return None;
    }
    next_word(tail, engine)
}

/// An unquoted edit ends at the caret. Only insert before a boundary or a
/// clause that can follow the value, or `SET status =  DEFAULT` would get two
/// right-hand sides. A comment can hide the existing value from a space check.
fn room_for_value(mut rest: &str, engine: Engine) -> bool {
    if rest.starts_with(|c: char| !c.is_whitespace() && !"),;".contains(c))
        && !rest.starts_with("::")
        && !rest.starts_with("/*")
        && !engine.spec().sql.opens_line_comment(rest.as_bytes())
    {
        return false;
    }
    let mut joining = false;
    while let Some((word, tail)) = next_word(rest, engine) {
        // LEFT and RIGHT can also be functions. Look for the JOIN.
        if is_join_modifier(word) {
            joining = true;
            rest = tail;
            continue;
        }
        if joining {
            return word.eq_ignore_ascii_case("join");
        }
        if word.is_empty() {
            return tail.is_empty()
                || tail.starts_with([')', ',', ';'])
                || tail.starts_with("::") && engine.spec().sql.postfix_cast();
        }
        if let Some(required) = engine.spec().sql.following_clause(word) {
            rest = tail;
            for expected in required {
                let Some((word, next)) = next_word(rest, engine) else {
                    return false;
                };
                if !word.eq_ignore_ascii_case(expected) {
                    return false;
                }
                rest = next;
            }
            return true;
        }
        if word.eq_ignore_ascii_case("collate") {
            return next_word(tail, engine).is_some_and(|(name, rest)| {
                if name.is_empty() {
                    return rest.starts_with(['`', '"']) && name_end(rest, 0, engine).is_some();
                }
                name.starts_with(|c: char| c.is_alphabetic() || c == '_')
                    && !is_keyword(name)
                    && !opens_clause(name)
            });
        }
        if word.eq_ignore_ascii_case("qualify") {
            // Skip unary NOT, but keep rejecting a column followed by NOT IN,
            // NOT LIKE or NOT BETWEEN.
            if !engine.spec().sql.qualify_clause() {
                return false;
            }
            let mut predicate = tail;
            while let Some((first, rest)) = next_word(predicate, engine) {
                if first.eq_ignore_ascii_case("not") {
                    predicate = rest;
                    continue;
                }
                if first.is_empty() {
                    return rest.starts_with(['(', '`', '"']);
                }
                return !is_keyword(first) && !opens_clause(first)
                    || ["case", "true", "false", "cast", "coalesce", "exists"]
                        .iter()
                        .any(|word| first.eq_ignore_ascii_case(word));
            }
            return false;
        }
        // Both can be columns (`status = format AND settings = 1`),
        // and format(...) is a call. Require the shape of a clause.
        if engine.spec().sql.query_option(word) {
            let setting = |text: &str| {
                after_option_name(text, engine)
                    .is_some_and(|(word, tail)| word.is_empty() && tail.starts_with('='))
            };
            if word.eq_ignore_ascii_case("settings") {
                return setting(tail);
            }
            return after_option_name(tail, engine).is_some_and(|(next, rest)| {
                next.is_empty() && (rest.is_empty() || rest.starts_with([')', ';']))
                    || next.eq_ignore_ascii_case("settings") && setting(rest)
            });
        }
        const FOLLOWING: &[&str] = &[
            "join",
            "and",
            "or",
            "is",
            "then",
            "else",
            "end",
            "when",
            "as",
            "from",
            "where",
            "returning",
            "group",
            "having",
            "order",
            "limit",
            "offset",
            "fetch",
            "for",
            "union",
            "intersect",
            "except",
            "window",
        ];
        return FOLLOWING.iter().any(|next| word.eq_ignore_ascii_case(next));
    }
    false
}

/// A column whose value is being written.
#[derive(Debug, PartialEq, Eq)]
struct ValueSite {
    /// The schema in front of the qualifier, where one is written.
    schema: Option<String>,
    qualifier: Option<String>,
    column: String,
}

/// The column whose value belongs at the end of `head`, which is [`code`]:
/// after `=`, `<>` or `!=`, a `SET`'s among them, and in an `IN` list after
/// its parenthesis and each comma.
fn value_site(engine: Engine, head: &str) -> Option<ValueSite> {
    let head = head.trim_end();
    let compared = ["<>", "!=", "="]
        .iter()
        .find_map(|operator| head.strip_suffix(operator));
    let column = match compared {
        Some(column) => column,
        None if head.ends_with(['(', ',']) => {
            let open = open_parenthesis(head)?;
            let (before, list) = (&head[..open], &head[open + 1..]);
            let subquery = tokens(list).first().is_some_and(|first| {
                ["select", "with", "values", "from"]
                    .iter()
                    .any(|keyword| first.eq_ignore_ascii_case(keyword))
            });
            let before = without_word(before, "in").filter(|_| !subquery)?;
            without_word(before, "not").unwrap_or(before)
        }
        None => return None,
    };

    let (before, column) = name_before(engine, column.trim_end())?;
    // Space may stand on either side of a dot, or a comment did.
    let owner = |before: &'_ str| match before.trim_end().strip_suffix('.') {
        Some(before) => {
            name_before(engine, before.trim_end()).map(|(before, name)| (before.len(), Some(name)))
        }
        None => Some((before.len(), None)),
    };
    let (end, qualifier) = owner(before)?;
    let (end, schema) = owner(&before[..end])?;
    let before = &before[..end];
    // The database is in front of that, which `Source::database` is not
    // compared with.
    if before.trim_end().ends_with('.') {
        return None;
    }
    // A variable, a parameter or a cast's type is no column, and one behind an
    // operator is not what is compared: `note || status = `.
    let operand = before
        .trim_end()
        .ends_with(|c: char| "|+-*/%^&#~<>=!".contains(c));
    (!operand && !before.ends_with(['@', ':'])).then_some(ValueSite {
        schema,
        qualifier,
        column,
    })
}

/// `text` less `word` at its end, when that is the whole of its last word.
fn without_word<'a>(text: &'a str, word: &str) -> Option<&'a str> {
    let text = text.trim_end();
    let start = name_start(text);
    text[start..]
        .eq_ignore_ascii_case(word)
        .then(|| &text[..start])
}

/// The name `text` ends with, bare or quoted as the engine quotes one, and
/// what is in front of it.
fn name_before(engine: Engine, text: &str) -> Option<(&str, String)> {
    let Some(quote) = text.chars().next_back().filter(|c| matches!(c, '"' | '`')) else {
        let start = name_start(text);
        return (start < text.len()).then(|| (&text[..start], text[start..].to_string()));
    };
    let open = text[..text.len() - 1].rfind(quote)?;
    let name = engine.unquote_identifier(&text[open..]);
    // Not a name on this engine, or one holding the quote, cut in half.
    let whole = name != text[open..] && !text[..open].ends_with(quote);
    whole.then(|| (&text[..open], name))
}

/// Where the bare word `text` ends with starts. Unlike [`word_before`] it
/// takes a letter outside ASCII, or `größe` would read as a column called `e`.
fn name_start(text: &str) -> usize {
    text.bytes()
        .rposition(|byte| !(is_ident_byte(byte) || !byte.is_ascii()))
        .map_or(0, |before| before + 1)
}

/// The word-shaped tokens of a statement, in order. Dots are kept inside a
/// token so `public.accounts` stays one name rather than becoming two.
fn tokens(sql: &str) -> Vec<&str> {
    token_ranges(sql)
        .into_iter()
        .map(|range| &sql[range])
        .collect()
}

/// Where each of [`tokens`] sits.
fn token_ranges(sql: &str) -> Vec<Range<usize>> {
    let bytes = sql.as_bytes();
    let mut tokens = Vec::new();
    let mut index = 0;

    while index < bytes.len() {
        if is_ident_byte(bytes[index]) || bytes[index] == b'.' {
            let start = index;
            while index < bytes.len() && (is_ident_byte(bytes[index]) || bytes[index] == b'.') {
                index += 1;
            }
            tokens.push(start..index);
        } else {
            index += 1;
        }
    }

    tokens
}

fn opens_clause(word: &str) -> bool {
    CLAUSE_OPENERS
        .iter()
        .any(|opener| opener.eq_ignore_ascii_case(word))
}

/// A catalog name like `Order` still needs quoting where `OrderItems` does not.
fn catalog_identifier(engine: Engine, name: &str) -> String {
    // SQLite rejects these as bare table or column names even though the
    // editor doesn't treat them as clause keywords. Keep them out of the
    // alias and suggestion logic that also uses `is_keyword`.
    const RESERVED: &[&str] = &[
        "add",
        "alter",
        "autoincrement",
        "check",
        "collate",
        "commit",
        "constraint",
        "create",
        "default",
        "deferrable",
        "delete",
        "drop",
        "escape",
        "foreign",
        "if",
        "index",
        "isnull",
        "nothing",
        "notnull",
        "primary",
        "references",
        "to",
        "transaction",
        "unique",
    ];
    if is_keyword(name) || RESERVED.iter().any(|word| word.eq_ignore_ascii_case(name)) {
        engine.quote_identifier(name)
    } else {
        engine.quote_identifier_if_needed(name)
    }
}

fn is_keyword(token: &str) -> bool {
    KEYWORDS.iter().any(|keyword| {
        keyword
            .split(' ')
            .any(|word| word.eq_ignore_ascii_case(token))
    }) || SOURCE_KEYWORDS
        .iter()
        .any(|keyword| keyword.eq_ignore_ascii_case(token))
}

/// The text around the word being completed.
#[derive(Clone, Copy)]
struct Around<'a> {
    /// The statement the caret is in, whole.
    statement: &'a str,
    /// The buffer up to the word.
    before: &'a str,
    /// The statement up to the word, and from the caret on.
    head: &'a str,
    tail: &'a str,
}

impl Around<'_> {
    /// Keep the whole statement for column completion, including grouped
    /// joins, subqueries and the SQL inside a routine.
    fn column_sources(&self, engine: Engine) -> Vec<Source> {
        let sql = code_with_routines(self.statement, engine, true);
        sources(&spelled_out(&sql), engine)
    }

    /// The keyword the name being typed follows, past a schema typed in
    /// front of it.
    fn source(&self) -> Option<&str> {
        let tokens = tokens(self.before);
        let name = tokens.len().checked_sub(1)?;
        match tokens[name].ends_with('.') {
            true => tokens.get(name.checked_sub(1)?).copied(),
            false => Some(tokens[name]),
        }
    }

    /// Whether a relation written here can carry an alias: after `FROM` or
    /// `JOIN`, with nothing behind the caret that already is one.
    ///
    /// Not `DELETE FROM`, where SQLite and SQL Server take no alias, nor the
    /// other source keywords, where none does.
    fn takes_alias(&self) -> bool {
        let tokens = tokens(self.before);
        let after_delete = tokens
            .iter()
            .rev()
            .skip_while(|token| token.ends_with('.'))
            .nth(1)
            .is_some_and(|token| token.eq_ignore_ascii_case("delete"));
        let follows = self.source().is_some_and(|keyword| {
            ["from", "join"]
                .iter()
                .any(|k| keyword.eq_ignore_ascii_case(k))
        });
        follows && !after_delete && self.next().is_none_or(|next| next != Next::Name)
    }

    /// Whether a join condition can be written here as well: after `JOIN`,
    /// in front of no `ON` of the statement's own. Not after `CROSS JOIN` or
    /// `NATURAL JOIN`, which take none.
    fn takes_condition(&self) -> bool {
        let unconditional = tokens(self.before)
            .iter()
            .rev()
            .skip_while(|token| token.ends_with('.'))
            .skip(1)
            .take_while(|token| is_join_modifier(token))
            .any(|token| {
                ["cross", "natural"]
                    .iter()
                    .any(|k| token.eq_ignore_ascii_case(k))
            });
        self.source()
            .is_some_and(|keyword| keyword.eq_ignore_ascii_case("join"))
            && !unconditional
            && self.next().is_none_or(|next| next != Next::Condition)
    }

    /// What the text behind the caret opens with, when it is anything.
    fn next(&self) -> Option<Next> {
        let rest = self.tail.trim_start();
        let first = *rest.as_bytes().first()?;
        // The caret is inside a word, or in front of a quoted name or a
        // call's arguments: whatever is written here is not the whole name.
        let inside = rest.len() == self.tail.len() && is_ident_byte(first);
        // Nor is it known past a comment, which may sit in front of an alias.
        let comment = rest.starts_with("--") || rest.starts_with("/*");
        if inside || comment || matches!(first, b'"' | b'`' | b'[' | b']' | b'(' | b'.') {
            return Some(Next::Name);
        }
        if !is_ident_byte(first) {
            return Some(Next::Other);
        }
        let token = tokens(rest).into_iter().next()?;
        Some(match token {
            token
                if ["on", "using"]
                    .iter()
                    .any(|k| token.eq_ignore_ascii_case(k)) =>
            {
                Next::Condition
            }
            token if is_keyword(token) && !token.eq_ignore_ascii_case("as") => Next::Other,
            _ => Next::Name,
        })
    }
}

/// A word that may stand between a join's kind and its `JOIN`.
fn is_join_modifier(token: &str) -> bool {
    [
        "cross",
        "natural",
        "inner",
        "left",
        "right",
        "full",
        "outer",
        "semi",
        "anti",
        "asof",
        "positional",
    ]
    .iter()
    .any(|modifier| token.eq_ignore_ascii_case(modifier))
}

/// The part of `head` whose relations a condition at its end can name: less
/// every parenthesis already closed, and from the one the caret is inside.
/// A subquery's relations, or a CTE's, are out of reach of the query around
/// it, and the reverse.
fn reach(head: &str, engine: Engine) -> String {
    let mut reach = String::new();
    let mut opened = Vec::new();
    for (index, character) in head.char_indices() {
        match character {
            '(' => {
                opened.push((reach.len(), index));
                reach.push('(');
            }
            ')' => match opened.pop() {
                Some((start, open)) => {
                    reach.truncate(start);
                    reach.push_str(reached_group(&head[open..=index], engine));
                }
                None => {
                    reach.clear();
                    reach.push_str("()");
                }
            },
            _ => reach.push(character),
        }
    }
    let mut reach = match opened.last() {
        Some(&(open, _)) => reach.split_off(open),
        None => reach,
    };
    // The query on the other side of a `UNION` is as far out of reach.
    match set_operators(&reach).last() {
        Some(operator) => reach.split_off(operator.end),
        None => reach,
    }
}

/// A closed group keeps the words on either side apart. Keep a lone
/// table hint too, or `orders (NOLOCK)` would read as `orders()`.
fn reached_group(group: &str, engine: Engine) -> &str {
    if engine.spec().sql.bare_table_hint(&group[1..]) {
        group
    } else {
        "()"
    }
}

/// [`reach`] for the text behind the caret: what of `tail` belongs to the
/// query the caret is in, and where the parenthesis around that query closes.
fn reach_ahead(tail: &str, engine: Engine) -> (String, Option<usize>) {
    let mut reach = String::new();
    let mut depth = 0;
    let mut open = 0;
    let mut close = None;
    for (index, character) in tail.char_indices() {
        match character {
            '(' => {
                if depth == 0 {
                    open = index;
                }
                depth += 1;
            }
            ')' if depth == 0 => {
                close = Some(index);
                break;
            }
            ')' => {
                depth -= 1;
                if depth == 0 {
                    reach.push_str(reached_group(&tail[open..=index], engine));
                }
            }
            _ if depth == 0 => reach.push(character),
            _ => {}
        }
    }
    if let Some(operator) = set_operators(&reach).first() {
        reach.truncate(operator.start);
    }
    (reach, close)
}

/// Where each word that sets one query beside another sits.
fn set_operators(code: &str) -> Vec<Range<usize>> {
    words(code)
        .into_iter()
        .filter(|word| {
            ["union", "intersect", "except"]
                .iter()
                .any(|operator| code[word.clone()].eq_ignore_ascii_case(operator))
        })
        .collect()
}

/// Where the parenthesis `text` ends inside of opens.
fn open_parenthesis(text: &str) -> Option<usize> {
    let mut closed = 0;
    text.bytes().rposition(|byte| {
        match byte {
            b')' => closed += 1,
            b'(' if closed == 0 => return true,
            b'(' => closed -= 1,
            _ => {}
        }
        false
    })
}

/// `query` with everything it reads from where [`sources`]
/// finds it: a `FROM` of its own for each relation behind a comma, and a `.`,
/// which names nothing in the catalog, for each source that is no bare name, or
/// `..` where it is a name all the same. A
/// source passed over, or taken for another's alias, would leave the ones that
/// are read looking like all there is.
fn spelled_out(query: &str) -> String {
    const ENDS_LIST: &[&str] = &[
        "where",
        "group",
        "having",
        "window",
        "order",
        "limit",
        "offset",
        "fetch",
        "for",
        "set",
        "select",
        "values",
        "returning",
    ];
    let named = |byte: u8| is_ident_byte(byte) || !byte.is_ascii();
    let bytes = query.as_bytes();
    let alters = tokens(query)
        .first()
        .is_some_and(|first| first.eq_ignore_ascii_case("alter"));
    let mut spelled = String::with_capacity(query.len());
    // Whether a comma here sets two sources apart, and whether one is due.
    let (mut list, mut due) = (false, false);
    let mut outer_lists = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        let start = index;
        index += 1;
        match bytes[start] {
            quote @ (b'"' | b'`') => {
                index = literal_end(query, start, false).unwrap_or(bytes.len());
                let name = query[start..index].trim_matches(quote as char);
                let bare = name.bytes().all(is_ident_byte) && !is_keyword(name);
                // Keep a standalone name's quotes for aliases in generated
                // joins. Inside a dotted name they would split the token.
                let first = !spelled.ends_with('.');
                let last = bytes.get(index) != Some(&b'.');
                if bare && first && last {
                    spelled.push_str(&query[start..index]);
                } else {
                    if first {
                        spelled.push(' ');
                    }
                    spelled.push_str(if bare { name } else { ".." });
                    if last {
                        spelled.push(' ');
                    }
                }
                due = false;
            }
            // A file, read by its path.
            b'\'' if due => {
                spelled.push_str(" . '");
                due = false;
            }
            b',' if list => {
                spelled.push_str(" from ");
                due = true;
            }
            b'(' => {
                // Only an empty group stands for a hidden subquery. A
                // grouped join still starts with the table we are due.
                if due && bytes.get(index) == Some(&b')') {
                    spelled.push_str(" . ");
                    due = false;
                }
                outer_lists.push(list);
                list = due;
                spelled.push('(');
            }
            b')' => {
                list = outer_lists.pop().unwrap_or(false);
                due = false;
                spelled.push(')');
            }
            byte if named(byte) => {
                while index < bytes.len() && named(bytes[index]) {
                    index += 1;
                }
                let word = &query[start..index];
                let is = |keyword: &str| word.eq_ignore_ascii_case(keyword);
                // `IS DISTINCT FROM` compares, and reads from nothing. The two
                // stand side by side: a `SELECT DISTINCT * FROM` reads.
                let compares = is("from") && without_word(&query[..start], "distinct").is_some();
                if compares || (due && is("lateral")) {
                    continue;
                }
                // What follows `FOR UPDATE` is a lock's option, and a column
                // follows `ON DUPLICATE KEY UPDATE` and an `ALTER TABLE`'s.
                let assigns = is("update")
                    && (alters
                        || ["for", "key"]
                            .iter()
                            .any(|word| without_word(&query[..start], word).is_some()));
                if assigns {
                    spelled.push_str("set");
                    (list, due) = (false, false);
                    continue;
                }
                if due && is_keyword(word) {
                    spelled.push_str(" . ");
                }
                // A `DELETE` or a `MERGE` reads from what its `USING` names. A
                // join's lists columns, in a parenthesis.
                let reads = is("using") && !query[index..].trim_start().starts_with('(');
                // Before the `FROM`, MySQL's is a hint.
                let straight = is("straight_join") && list;
                due = is("from") || is("join") || straight || reads;
                list = (list || due || is("update")) && !ENDS_LIST.iter().any(|end| is(end));
                spelled.push_str(match word {
                    _ if reads => "from",
                    _ if straight => "join",
                    word if word.is_ascii() => word,
                    _ => "..",
                });
            }
            _ => spelled.push_str(&query[start..index]),
        }
    }
    if due {
        spelled.push_str(" .");
    }
    spelled
}

/// The text of each query around a caret between `head` and `tail`, innermost
/// first, without the queries nested in it. A parenthesis that holds no query,
/// an `IN` list's say, is one here that names no relation.
fn scopes(mut head: &str, mut tail: &str, engine: Engine) -> Vec<String> {
    let mut scopes = Vec::new();
    loop {
        let (ahead, close) = reach_ahead(tail, engine);
        scopes.push(format!("{} {ahead}", reach(head, engine)));
        let Some(open) = open_parenthesis(head) else {
            return scopes;
        };
        head = &head[..open];
        tail = close.map_or("", |close| &tail[close + 1..]);
    }
}

/// `sql` with each comment blanked and each string literal emptied, so that
/// the words in one are not read as the statement's own. A literal keeps its
/// quotes, or `status = 'x' ` would read as still waiting for its value. A
/// quoted name keeps its text but for what the readers of this would take for a
/// quote or a parenthesis of the statement's, so a column named with one is not
/// found by it.
fn code(sql: &str, engine: Engine) -> String {
    code_with_routines(sql, engine, false)
}

fn code_with_routines(sql: &str, engine: Engine, keep_routines: bool) -> String {
    let spec = &engine.spec().sql;
    let bytes = sql.as_bytes();
    let mut code = String::with_capacity(sql.len());
    let (mut index, mut copied) = (0, 0);
    while index < bytes.len() {
        let (end, blank) = match bytes[index] {
            b'$' if let Some(tag) = dollar_delimiter(sql, index, engine) => {
                let end = dollar_end(sql, index, tag);
                // Reuse the prefix already scanned. Cleaning it again for
                // every value in a multi-row INSERT would be quadratic.
                code.push_str(&sql[copied..index]);
                if keep_routines && routine_body(&code, engine) {
                    let body =
                        &sql[index + tag.len()..end.map_or(sql.len(), |end| end - tag.len())];
                    code.push_str(&code_with_routines(body, engine, false));
                } else {
                    code.push_str("''");
                }
                index = end.unwrap_or(bytes.len());
                copied = index;
                continue;
            }
            quote if quote == b'\'' || (quote == b'"' && spec.double_quoted_strings) => {
                (string_end(sql, index, engine).unwrap_or(bytes.len()), "''")
            }
            quote @ (b'"' | b'`' | b'[') if quote != b'[' || spec.bracketed_names() => {
                let end = if quote == b'[' {
                    bracket_end(sql, index)
                } else {
                    name_end(sql, index, engine)
                };
                if let Some(end) = end {
                    let name = &sql[index + 1..end - 1];
                    // Readers below understand symmetric quotes.
                    let quote = if quote == b'[' { '"' } else { quote as char };
                    code.push_str(&sql[copied..index]);
                    code.push(quote);
                    let name = name.replace(['(', ')', '\'', '"', '`', '\\'], "?");
                    // Its dots are its own, and put back below.
                    code.push_str(&name.replace('.', "\0"));
                    code.push(quote);
                    (index, copied) = (end, end);
                } else {
                    // A stray quote, as in [5" pipe], must not open a
                    // quoted name again when spelled_out reads the result.
                    code.push_str(&sql[copied..index]);
                    code.push(' ');
                    index += 1;
                    copied = index;
                }
                continue;
            }
            _ if spec.opens_line_comment(&bytes[index..]) => (
                sql[index..]
                    .find('\n')
                    .map_or(bytes.len(), |offset| index + offset),
                " ",
            ),
            b'/' if bytes.get(index + 1) == Some(&b'*') => {
                (comment_end(sql, index, engine).unwrap_or(bytes.len()), " ")
            }
            _ => {
                index += 1;
                continue;
            }
        };
        code.push_str(&sql[copied..index]);
        code.push_str(blank);
        (index, copied) = (end, end);
    }
    code.push_str(&sql[copied..]);
    closed_up(&code).replace('\0', ".")
}

/// `code` without the space that may stand on either side of a dot between two
/// names, at which they would read as two. Not before a keyword: that dot is
/// still waiting for its name (`SELECT o. FROM orders o`).
fn closed_up(code: &str) -> String {
    let mut parts = code.split('.');
    let mut closed = parts.next().unwrap_or_default().to_string();
    for part in parts {
        let owner = closed.trim_end();
        let word = &owner[name_start(owner)..];
        let decimal = owner.len() < closed.len() && part.starts_with(|c: char| c.is_ascii_digit());
        let named = !decimal
            && (owner.ends_with(['"', '`'])
                || word.starts_with(|c: char| !c.is_ascii_digit() && !is_keyword(word)));
        let member = part.trim_start();
        let next = member
            .find(|c: char| c.is_ascii() && !is_ident_byte(c as u8))
            .unwrap_or(member.len());
        if named {
            closed.truncate(owner.len());
        }
        closed.push('.');
        closed.push_str(match named && !is_keyword(&member[..next]) {
            true => member,
            false => part,
        });
    }
    closed
}

/// The names `code` writes in quotes.
fn quoted_names(code: &str) -> Vec<&str> {
    let mut names = Vec::new();
    let mut rest = code;
    while let Some(open) = rest.find(['"', '`']) {
        let quote = &rest[open..open + 1];
        let Some(end) = rest[open + 1..].find(quote) else {
            break;
        };
        names.push(&rest[open + 1..open + 1 + end]);
        rest = &rest[open + end + 2..];
    }
    names
}

/// Where each word of `sql` sits.
fn words(sql: &str) -> Vec<Range<usize>> {
    let bytes = sql.as_bytes();
    let mut words = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        let start = index;
        while index < bytes.len() && is_ident_byte(bytes[index]) {
            index += 1;
        }
        match index > start {
            true => words.push(start..index),
            false => index += 1,
        }
    }
    words
}

/// The names a `WITH` gives its queries: each word followed by `AS (`, or by
/// the list of its columns and then that.
fn ctes(code: &str) -> Vec<&str> {
    let words = words(code);
    let mut ctes = Vec::new();
    for (index, word) in words.iter().enumerate().skip(1) {
        if !code[word.clone()].eq_ignore_ascii_case("as") {
            continue;
        }
        // `AS NOT MATERIALIZED (` is the same query under a hint.
        let body = words[index + 1..]
            .iter()
            .take_while(|hint| {
                ["not", "materialized"]
                    .iter()
                    .any(|known| code[(*hint).clone()].eq_ignore_ascii_case(known))
            })
            .last()
            .unwrap_or(word)
            .end;
        if code[body..].trim_start().starts_with('(') {
            let before = code[..word.start].trim_end();
            let name = match before.strip_suffix(')').map(open_parenthesis) {
                Some(open) => words
                    .iter()
                    .rfind(|word| open.is_some_and(|open| word.end <= open)),
                None => words.get(index - 1),
            };
            ctes.extend(name.map(|name| &code[name.clone()]));
        }
    }
    ctes
}

/// What follows the caret, as far as an alias written at it is concerned.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Next {
    /// More of the name, or an alias the statement already gives it.
    Name,
    /// The join's own `ON` or `USING`.
    Condition,
    Other,
}

/// A relation a foreign key joins to one the statement holds.
#[derive(PartialEq, Eq)]
struct Join<'a> {
    /// Its schema and name, as the catalog spells them.
    target: CatalogName<'a>,
    /// The name the statement knows the held relation by.
    onto: String,
    /// Its column and the held relation's, for each column of the key.
    columns: Vec<(String, String)>,
}

/// A relation's foreign keys, by the relation each points at, as that
/// relation's column and this one's.
///
/// ponytail: a [`ForeignKey`] is one column of a key and does not say which
/// key, so two keys onto one relation and one key of two columns arrive
/// looking alike. No key names a column twice, so a column met again opens
/// the next key: `created_by` and `updated_by` both onto `users.id` are two
/// joins. That leans on a key's columns arriving together, and reads two
/// single-column keys onto different columns of one relation as one key of
/// two -- carry the constraint's name on `ForeignKey` if either is ever met.
fn foreign_keys(keys: &[ForeignKey]) -> Vec<(JoinTarget, Vec<(String, String)>)> {
    let mut grouped: Vec<(JoinTarget, Vec<(String, String)>)> = Vec::new();
    for key in keys {
        let target = (key.referenced_schema.clone(), key.referenced_table.clone());
        let columns = (key.referenced_column.clone(), key.column.clone());
        match grouped.iter_mut().find(|(held, _)| held == &target) {
            Some((_, held)) => held.push(columns),
            None => grouped.push((target, vec![columns])),
        }
    }
    grouped
        .into_iter()
        .flat_map(|(target, columns)| {
            let mut keys: Vec<Vec<(String, String)>> = Vec::new();
            for (theirs, ours) in columns {
                let repeats = keys.last().is_none_or(|key| {
                    key.iter().any(|(held_theirs, held_ours)| {
                        held_theirs == &theirs || held_ours == &ours
                    })
                });
                match keys.last_mut().filter(|_| !repeats) {
                    Some(key) => key.push((theirs, ours)),
                    None => keys.push(vec![(theirs, ours)]),
                }
            }
            keys.into_iter().map(move |key| (target.clone(), key))
        })
        .collect()
}

/// The schema and relation a foreign key points at, as the key spells them.
type JoinTarget = (String, String);

/// Words an alias cannot be without quoting, beyond the keywords completion
/// offers. Short ones only: an alias is a relation's initials.
const RESERVED_ALIASES: &[&str] = &[
    "add", "all", "any", "at", "do", "for", "go", "if", "int", "key", "no", "of", "on", "or",
    "row", "set", "to", "top", "use",
];

/// The alias a relation is given: the initials of the words in its name,
/// numbered when the statement already uses them or they spell a keyword.
fn alias_for(relation: &str, taken: &[String]) -> String {
    let mut initials = String::new();
    let mut previous: Option<char> = None;
    for character in relation.chars() {
        let starts_word = previous.is_none_or(|previous| {
            !previous.is_ascii_alphanumeric()
                || (previous.is_ascii_lowercase() && character.is_ascii_uppercase())
        });
        if starts_word && character.is_ascii_alphanumeric() {
            initials.push(character.to_ascii_lowercase());
        }
        previous = Some(character);
    }
    // A name with no letters to take, or one whose first is a digit, which
    // cannot open an identifier.
    if !initials.starts_with(|first: char| first.is_ascii_lowercase()) {
        initials.insert(0, 't');
    }

    let free = |alias: &str| {
        !is_keyword(alias)
            && !RESERVED_ALIASES.contains(&alias)
            && !taken.iter().any(|held| held.eq_ignore_ascii_case(alias))
    };
    if free(&initials) {
        return initials;
    }
    (2..)
        .map(|number| format!("{initials}{number}"))
        .find(|alias| free(alias))
        .unwrap_or(initials)
}

/// Whether the caret sits where a relation name belongs — straight after
/// `FROM`, `JOIN`, `UPDATE`, `INSERT INTO` or `TABLE`.
fn expects_relation(before: &str) -> bool {
    tokens(before).last().is_some_and(|last| {
        SOURCE_KEYWORDS
            .iter()
            .any(|keyword| last.eq_ignore_ascii_case(keyword))
    })
}

/// A relation a statement reads from or writes to, as it names it.
struct Source {
    database: Option<String>,
    schema: Option<String>,
    relation: String,
    alias: Option<String>,
    quoted_alias: bool,
    /// Whether the alias may be no alias but the word that opens the next
    /// clause.
    doubtful: bool,
    /// A table function or a column alias list changes what the name exposes.
    unknown_columns: bool,
}

/// Every relation named after a source keyword, in order.
fn sources(statement: &str, engine: Engine) -> Vec<Source> {
    let ranges = token_ranges(statement);
    let tokens = tokens(statement);
    // In `"OrderItems"OI` the quote before OI belongs to the table.
    let quoted = |i: usize| {
        let bytes = statement.as_bytes();
        let open = bytes[..ranges[i].start].last();
        matches!(open, Some(b'"' | b'`')) && open == bytes.get(ranges[i].end)
    };
    let mut sources = Vec::new();
    let mut index = 0;

    while index < tokens.len() {
        let is_source = SOURCE_KEYWORDS
            .iter()
            .any(|keyword| tokens[index].eq_ignore_ascii_case(keyword));

        let Some(name) = tokens.get(index + 1).filter(|_| is_source) else {
            index += 1;
            continue;
        };
        if is_keyword(name) {
            index += 1;
            continue;
        }

        // A schema-qualified name binds under its last segment: `FROM
        // public.accounts` puts `accounts.` in reach, which is what anyone
        // types next.
        let mut segments = name.rsplit('.');
        let relation = segments.next().unwrap_or(name).to_string();
        let schema = segments.next().map(str::to_string);
        let database = segments.next().map(str::to_string);

        // A single table hint can follow either the name or its alias.
        let list = |i: usize| {
            let end = ranges[i].end + usize::from(quoted(i));
            statement[end..].trim_start().strip_prefix('(')
        };
        let changes_columns = |rest: &str| !engine.spec().sql.bare_table_hint(rest);
        // An INSERT's list names the columns it writes.
        let into = tokens[index].eq_ignore_ascii_case("into");
        let arguments = list(index + 1).filter(|_| !into);
        let function = arguments.is_some_and(changes_columns);
        // A table function's alias follows the closing parenthesis and
        // optional WITH ORDINALITY. No argument can be its alias.
        let after_list = |args: &str| {
            let end =
                statement.len() - args.len() + reach_ahead(args, engine).1.unwrap_or(args.len());
            ranges.partition_point(|range| range.start < end)
        };
        let mut after = arguments.map_or(index + 2, after_list);
        let partition = |token: &str| token.eq_ignore_ascii_case("partition");
        if arguments.is_none()
            && engine.spec().sql.partition_selection()
            && tokens.get(after).is_some_and(|token| partition(token))
            && let Some(partitions) = list(after)
        {
            after = after_list(partitions);
        }
        if function
            && let Some([with, ordinality]) = tokens.get(after..after + 2)
            && with.eq_ignore_ascii_case("with")
            && ordinality.eq_ignore_ascii_case("ordinality")
        {
            after += 2;
        }
        let named = tokens
            .get(after)
            .is_some_and(|token| token.eq_ignore_ascii_case("as"));
        let at = after + usize::from(named);
        let alias = tokens
            .get(at)
            .filter(|alias| !is_keyword(alias) || (partition(alias) && list(at).is_some()));
        let doubtful = !named && alias.is_some_and(|alias| opens_clause(alias));
        let pivots = |alias: &&&str| {
            ["pivot", "unpivot"]
                .iter()
                .any(|word| word.eq_ignore_ascii_case(alias))
        };
        let renamed = alias.filter(|alias| !doubtful || pivots(alias)).is_some()
            && list(at).is_some_and(changes_columns);
        let unknown_columns = function || (!into && renamed);
        sources.push(Source {
            database,
            schema,
            relation,
            alias: alias.map(|alias| (*alias).to_string()),
            quoted_alias: alias.is_some() && quoted(at),
            unknown_columns,
            doubtful,
        });

        index += 2;
    }

    sources
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{Engine, Relation, RelationKind, Routine, RoutineKind, Schema};

    /// A provider whose cache already holds every relation's columns, as it
    /// would once the statement had named them and the fetches had landed.
    ///
    /// `workspace: None` — these drive [`SchemaCompletions::items`], which
    /// reports what it wants rather than asking for it. What is *not* held is
    /// tested separately, in the two tests that build their own cache.
    fn detached(catalog: Catalog, columns: &[(&str, &str, &[&str])]) -> SchemaCompletions {
        let held = columns
            .iter()
            .map(|(schema, relation, columns)| {
                (
                    (schema.to_string(), relation.to_string()),
                    ColumnState::Loaded(Described {
                        columns: columns.iter().map(|column| column.to_string()).collect(),
                        ..Described::default()
                    }),
                )
            })
            .collect();
        SchemaCompletions {
            engine: Engine::Postgres,
            catalog: Arc::new(catalog),
            columns: Rc::new(RefCell::new(held)),
            other: None,
            qualify: false,
            alias: false,
            workspace: None,
            fuzzy: RefCell::new(Fuzzy::new()),
        }
    }

    fn relation(name: &str) -> Relation {
        Relation {
            name: name.to_string(),
            kind: RelationKind::Table,
            partition_of: None,
            size: None,
            rows: None,
            comment: None,
        }
    }

    const COLUMNS: &[(&str, &str, &[&str])] = &[
        ("public", "accounts", &["id", "email", "created_at"]),
        ("public", "orders", &["id", "account_id", "total"]),
        ("audit", "events", &["id", "payload"]),
    ];

    fn schemas() -> Catalog {
        Catalog {
            schemas: vec![
                Schema {
                    name: "public".to_string(),
                    relations: vec![relation("accounts"), relation("orders")],
                    routines: vec![Routine {
                        name: "recalculate_totals".to_string(),
                        kind: RoutineKind::Procedure,
                        identity_arguments: String::new(),
                        result_type: String::new(),
                        language: "plpgsql".to_string(),
                        definition: String::new(),
                    }],
                    sequences: Vec::new(),
                },
                Schema {
                    name: "audit".to_string(),
                    relations: vec![relation("events")],
                    routines: Vec::new(),
                    sequences: Vec::new(),
                },
            ],
            database: None,
            ..Default::default()
        }
    }

    fn catalog() -> SchemaCompletions {
        detached(schemas(), COLUMNS)
    }

    /// The labels offered for a caret at `|`.
    fn labels(sql: &str) -> Vec<String> {
        labels_on(Engine::Postgres, sql)
    }

    /// [`labels`] on another engine's dialect.
    fn labels_on(engine: Engine, sql: &str) -> Vec<String> {
        let offset = sql.find('|').expect("the test must mark the caret");
        let sql = sql.replace('|', "");
        SchemaCompletions {
            engine,
            ..catalog()
        }
        .items(&sql, offset)
        .0
        .into_iter()
        .map(|(_, candidate)| candidate.label)
        .collect()
    }

    #[test]
    fn after_from_it_offers_relations() {
        let offered = labels("SELECT * FROM acc|");
        assert_eq!(offered.first().map(String::as_str), Some("accounts"));
    }

    #[test]
    fn after_from_it_offers_no_keywords() {
        let offered = labels("SELECT * FROM a|");
        assert!(
            !offered.iter().any(|label| label == "AND"),
            "a relation position offered a keyword: {offered:?}"
        );
    }

    #[test]
    fn definition_words_leave_relation_names_aliases_and_raw_filters_alone() {
        assert!(
            !labels("SELECT * FROM tab|")
                .iter()
                .any(|name| name == "TABLE")
        );
        assert_eq!(
            labels("SELECT text.| FROM accounts text"),
            labels("SELECT accounts.| FROM accounts")
        );
        assert!(
            !filter_items(Engine::Postgres, "accounts", "tab|")
                .iter()
                .any(|(_, name)| name == "TABLE")
        );
    }

    #[test]
    fn it_offers_schemas_where_a_relation_belongs() {
        assert!(labels("SELECT * FROM aud|").contains(&"audit".to_string()));
    }

    #[test]
    fn a_schema_qualifier_offers_its_relations() {
        assert_eq!(labels("SELECT * FROM audit.|"), vec!["events".to_string()]);
    }

    #[test]
    fn a_relation_qualifier_offers_its_columns() {
        assert_eq!(
            labels("SELECT accounts.| FROM accounts"),
            vec![
                "id".to_string(),
                "email".to_string(),
                "created_at".to_string()
            ]
        );
    }

    #[test]
    fn an_alias_offers_the_relations_columns() {
        assert_eq!(
            labels("SELECT o.| FROM orders o"),
            vec![
                "id".to_string(),
                "account_id".to_string(),
                "total".to_string()
            ]
        );
    }

    #[test]
    fn an_as_alias_is_read_the_same_way() {
        assert_eq!(
            labels("SELECT o.| FROM orders AS o"),
            vec![
                "id".to_string(),
                "account_id".to_string(),
                "total".to_string()
            ]
        );
    }

    #[test]
    fn an_alias_beats_a_relation_of_the_same_name() {
        // `orders o` makes `o` mean orders. Nothing else may claim it.
        assert!(labels("SELECT o.| FROM orders o").contains(&"total".to_string()));
    }

    #[test]
    fn an_unknown_qualifier_offers_nothing() {
        assert!(labels("SELECT nothing.| FROM accounts").is_empty());
    }

    #[test]
    fn columns_of_the_named_relation_come_before_keywords() {
        let offered = labels("SELECT e| FROM accounts");
        let email = offered.iter().position(|label| label == "email");
        let end = offered.iter().position(|label| label == "END");
        assert!(
            email < end,
            "a column of the statement's own relation ranked below a keyword: {offered:?}"
        );
    }

    #[test]
    fn a_schema_qualified_relation_still_binds_its_columns() {
        assert!(labels("SELECT accounts.| FROM public.accounts").contains(&"email".to_string()));
    }

    #[test]
    fn nothing_typed_and_nothing_qualified_offers_nothing() {
        assert!(labels("SELECT * FROM |").is_empty());
        assert!(labels("|").is_empty());
    }

    #[test]
    fn a_string_literal_suppresses_everything() {
        assert!(labels("SELECT * FROM accounts WHERE email = 'acc|'").is_empty());
    }

    #[test]
    fn a_closed_string_does_not_suppress_what_follows() {
        assert!(!labels("SELECT * FROM accounts WHERE email = 'x' AND ema|").is_empty());
    }

    #[test]
    fn an_escaped_quote_does_not_end_the_literal() {
        assert!(labels("SELECT * FROM accounts WHERE email = 'it''s acc|'").is_empty());
    }

    /// [`catalog`] on `engine`, with an enum column on two of its relations
    /// and one of the same name that is not an enum on the third.
    fn with_choices(engine: Engine) -> SchemaCompletions {
        let completions = SchemaCompletions {
            engine,
            ..detached(
                schemas(),
                &[
                    ("public", "accounts", &["id", "status", "größe", "note"]),
                    ("public", "orders", &["id", "status", "account_id", "mark"]),
                    ("audit", "events", &["id", "status", "Kind"]),
                ],
            )
        };
        let hold = |schema: &str, relation: &str, column: &str, values: &[&str]| {
            let mut columns = completions.columns.borrow_mut();
            let key = (schema.to_string(), relation.to_string());
            let Some(ColumnState::Loaded(described)) = columns.get_mut(&key) else {
                panic!("{relation} is held");
            };
            let values = values.iter().map(|value| value.to_string()).collect();
            described.choices.insert(column.to_string(), values);
        };
        hold("public", "accounts", "status", &["draft", "in progress"]);
        hold(
            "public",
            "accounts",
            "größe",
            &["groß", "it's", r"a\b", "x, y"],
        );
        hold("public", "orders", "status", &["open", "paid"]);
        hold(
            "public",
            "orders",
            "mark",
            &["US$", "!bang", "^hat", "'90s"],
        );
        hold("audit", "events", "Kind", &["login"]);
        completions
    }

    /// The enum values offered for a caret at `|`, as they are written.
    fn values_on(engine: Engine, sql: &str) -> Vec<String> {
        let offset = sql.find('|').expect("the test must mark the caret");
        with_choices(engine)
            .items(&sql.replacen('|', "", 1), offset)
            .0
            .into_iter()
            .filter(|(_, candidate)| candidate.kind == CompletionItemKind::ENUM_MEMBER)
            .map(|(_, candidate)| candidate.written(engine))
            .collect()
    }

    fn values(sql: &str) -> Vec<String> {
        values_on(Engine::Postgres, sql)
    }

    /// `sql` once the first row offered at `|` is accepted.
    fn accepted_on(engine: Engine, sql: &str) -> Option<String> {
        let offset = sql.find('|').expect("the test must mark the caret");
        let mut sql = sql.replacen('|', "", 1);
        let (range, candidate) = with_choices(engine)
            .items(&sql, offset)
            .0
            .into_iter()
            .next()?;
        sql.replace_range(range, &candidate.written(engine));
        Some(sql)
    }

    fn accepted(sql: &str) -> Option<String> {
        accepted_on(Engine::Postgres, sql)
    }

    #[test]
    fn an_enum_columns_values_are_offered_where_one_is_compared_or_set() {
        let all = ["'draft'", "'in progress'"];
        for sql in [
            "SELECT * FROM accounts WHERE status = |",
            "SELECT * FROM accounts WHERE status =|",
            "SELECT * FROM accounts WHERE status <> |",
            "SELECT * FROM accounts WHERE status != | AND id = 1",
            "SELECT * FROM accounts WHERE STATUS = |",
            "SELECT * FROM accounts WHERE \"status\" = |",
            "SELECT * FROM accounts WHERE status = /* which? */ |",
            "SELECT * FROM accounts WHERE status = -- which?\n |",
            "SELECT * FROM accounts WHERE status IN ( |",
            "SELECT * FROM accounts WHERE status IN ( |)",
            "SELECT * FROM accounts WHERE status IN (\n  |\n)",
            "SELECT * FROM accounts WHERE status not in ('draft', |)",
            "SELECT * FROM accounts WHERE status IN ('a (b', NULL, |) AND id IN (1, 2)",
            "SELECT * FROM accounts WHERE status IN (lower('DRAFT'), |)",
            "SELECT * FROM accounts a WHERE a.status = |",
            "SELECT * FROM accounts AS a WHERE \"a\".\"status\" = |",
            "SELECT * FROM public.accounts WHERE public.accounts.status = |",
            "UPDATE accounts SET status = |",
            "UPDATE accounts SET note = 'x', status = | WHERE id = 1",
            "SELECT CASE WHEN status = | THEN 1 END FROM accounts",
            "SELECT 1; SELECT * FROM accounts WHERE status = |; SELECT * FROM orders",
            "SELECT DISTINCT * FROM accounts WHERE status = |",
            "SELECT DISTINCT \"note\" FROM accounts WHERE status = |",
            "SELECT * FROM \"public\".\"accounts\" WHERE status = |",
            "SELECT * FROM public.\"accounts\" AS \"a\" WHERE a.status = |",
        ] {
            assert_eq!(values(sql), all, "{sql}");
        }
        assert_eq!(
            values("SELECT * FROM audit.events WHERE kind = |"),
            ["'login'"]
        );
        // An `UPDATE` that no relation follows.
        for (engine, sql) in [
            (
                Engine::Postgres,
                "SELECT * FROM accounts WHERE status = | FOR UPDATE SKIP LOCKED",
            ),
            (
                Engine::Postgres,
                "SELECT * FROM accounts WHERE status = '|' FOR NO KEY UPDATE NOWAIT",
            ),
            (
                Engine::MySql,
                "INSERT INTO accounts (id) VALUES (1) ON DUPLICATE KEY UPDATE status = |",
            ),
            (
                Engine::MySql,
                "INSERT INTO accounts (id) VALUES (1) \
                 ON DUPLICATE KEY UPDATE note = 'x', status = |",
            ),
            (
                Engine::ClickHouse,
                "ALTER TABLE accounts UPDATE status = | WHERE id = 1",
            ),
            (
                Engine::ClickHouse,
                "ALTER TABLE accounts UPDATE note = 'x', id = 2 WHERE status = |",
            ),
        ] {
            assert_eq!(values_on(engine, sql), all, "{sql}");
        }
    }

    #[test]
    fn no_enum_value_is_offered_anywhere_else() {
        for sql in [
            "SELECT * FROM accounts WHERE status |",
            "SELECT * FROM accounts WHERE status >= |",
            "SELECT * FROM accounts WHERE status = 'draft' |",
            "SELECT * FROM accounts WHERE status = 'draft'|",
            "SELECT * FROM accounts WHERE status IN ('draft' |)",
            "SELECT * FROM accounts WHERE status IN (SELECT status, |",
            "SELECT * FROM accounts WHERE status = lower(|",
            "SELECT * FROM accounts WHERE note = |",
            "SELECT * FROM accounts WHERE missing = |",
            "SELECT * FROM accounts WHERE x.status = |",
            "SELECT * FROM accounts WHERE @status = |",
            "SELECT * FROM accounts WHERE note::status = |",
            "SELECT * FROM accounts WHERE status = |'draft'",
            "SELECT * FROM accounts WHERE status =| 'draft'",
            // Enter breaks the line here.
            "SELECT * FROM accounts WHERE status IN (|",
            "SELECT * FROM accounts WHERE status IN (|)",
            "SELECT * FROM accounts WHERE status IN ('draft',|)",
            // What follows the caret directly would be glued to the value.
            "SELECT * FROM accounts WHERE status = |draft",
            "SELECT * FROM accounts WHERE status = dr|aft AND id = 1",
            "SELECT * FROM accounts WHERE status = |(SELECT 'draft')",
            "SELECT * FROM accounts WHERE status = |\"note\"",
            "SELECT * FROM accounts WHERE status = | \"note\"",
            // An operand of what is compared, and not that itself.
            "SELECT * FROM accounts WHERE note || status = |",
            "SELECT * FROM accounts WHERE note ->> status = |",
            "SELECT * FROM accounts WHERE id + accounts.status IN ( |",
            // The list is behind the caret, not around it.
            "SELECT * FROM accounts WHERE status IN ('draft') ORDER BY id, |",
            "SELECT status IN ('draft'), | FROM accounts",
            "SELECT * FROM accounts WHERE status = -- dr|",
            "SELECT * FROM accounts WHERE status = /* dr| */ 'draft'",
            "SELECT status = |",
            // Not `status`, but a name ending in it.
            "SELECT * FROM accounts WHERE östatus = |",
        ] {
            assert_eq!(values(sql), Vec::<String>::new(), "{sql}");
        }
    }

    #[test]
    fn an_enum_column_is_looked_for_in_the_query_the_caret_is_in() {
        let accounts = ["'draft'", "'in progress'"];
        let orders = ["'open'", "'paid'"];
        // Two relations at one level have a `status` each.
        let joined = "SELECT * FROM accounts a JOIN orders o ON o.account_id = a.id WHERE ";
        assert!(values(&format!("{joined} status = |")).is_empty());
        assert_eq!(values(&format!("{joined} a.status = |")), accounts);
        assert_eq!(values(&format!("{joined} o.status = |")), orders);
        // One of them is not an enum's.
        assert!(values("SELECT * FROM orders, x JOIN events ON 1 = 1 WHERE status = |").is_empty());

        for (sql, wanted) in [
            (
                "SELECT * FROM accounts WHERE id IN (SELECT account_id FROM orders WHERE status = |)",
                orders,
            ),
            (
                "SELECT * FROM accounts WHERE id IN (SELECT id FROM orders) AND status = |",
                accounts,
            ),
            (
                "SELECT * FROM accounts WHERE status = | AND id IN (SELECT id FROM orders)",
                accounts,
            ),
            (
                "SELECT * FROM accounts a WHERE EXISTS (SELECT 1 FROM orders WHERE a.status = |)",
                accounts,
            ),
            (
                "SELECT id FROM accounts WHERE status = | UNION SELECT id FROM orders",
                accounts,
            ),
            (
                "SELECT id FROM accounts UNION SELECT id FROM orders WHERE status = |",
                orders,
            ),
            (
                "WITH late AS (SELECT * FROM orders WHERE status = |) SELECT * FROM late",
                orders,
            ),
        ] {
            assert_eq!(values(sql), wanted, "{sql}");
        }
        // Whatever the CTE selects, it is not the table's column.
        assert!(
            values("WITH orders AS (SELECT 1) SELECT * FROM orders WHERE status = |").is_empty()
        );
        assert!(
            values(
                "WITH orders (id, status) AS (SELECT 1, 'x') SELECT * FROM orders WHERE status = |"
            )
            .is_empty()
        );
        // A schema tells two relations of one name apart.
        let twice = "SELECT * FROM public.orders JOIN audit.orders ON true WHERE";
        assert_eq!(values(&format!("{twice} public.orders.status = |")), orders);
        assert!(values(&format!("{twice} audit.orders.status = |")).is_empty());
        assert!(values(&format!("{twice} orders.status = |")).is_empty());
        // Nor is it known what a relation the catalog lacks has.
        assert!(
            values("SELECT * FROM orders JOIN elsewhere e ON true WHERE status = |").is_empty()
        );
    }

    #[test]
    fn an_enum_column_is_not_offered_past_a_source_that_may_have_it() {
        for sql in [
            // A comma sets two relations apart, and names no alias.
            "SELECT * FROM orders, accounts WHERE status = |",
            "SELECT * FROM orders o, accounts a WHERE status = |",
            "SELECT * FROM orders o JOIN x ON true, accounts WHERE status = |",
            // A subquery's columns are not known, nor are they the outer query's.
            "SELECT * FROM accounts JOIN (SELECT * FROM orders) AS o ON true WHERE status = |",
            "SELECT * FROM accounts, LATERAL (SELECT * FROM orders) o WHERE status = |",
            "SELECT * FROM (SELECT note AS status FROM accounts) orders WHERE status = |",
            "SELECT * FROM accounts WHERE id IN \
             (SELECT id FROM (SELECT * FROM orders) AS o WHERE status = |)",
            "SELECT * FROM (SELECT * FROM orders) AS o WHERE o.status = |",
            // What a `DELETE` or a `MERGE` is `USING` is read from too.
            "DELETE FROM accounts USING orders WHERE status = |",
            "DELETE FROM accounts USING x, orders o WHERE status = |",
            "MERGE INTO accounts a USING orders o ON status = |",
            // A quoted name is one name, a keyword or not.
            "SELECT * FROM \"orders archive\" WHERE status = |",
            "SELECT * FROM \"orders\"\"x\" WHERE status = |",
            "SELECT * FROM accounts JOIN \"order\" ON true WHERE status = |",
            "SELECT DISTINCT * FROM orders JOIN accounts ON true WHERE status = |",
            // A schema that shares its name with a relation is not that one.
            "SELECT * FROM \"orders\".\"items\" WHERE status = |",
            "SELECT * FROM \"orders\".items WHERE status = |",
            "SELECT * FROM \"my orders\".\"orders\" WHERE status = |",
            // Nor is a file the relation its alias is called after.
            "SELECT * FROM 'orders.csv' orders WHERE status = |",
        ] {
            assert_eq!(values(sql), Vec::<String>::new(), "{sql}");
        }
        for (sql, wanted) in [
            (
                "SELECT * FROM orders, accounts WHERE accounts.status = |",
                ["'draft'", "'in progress'"],
            ),
            (
                "DELETE FROM accounts USING orders WHERE accounts.status = |",
                ["'draft'", "'in progress'"],
            ),
            // A join's `USING` lists columns.
            (
                "SELECT * FROM accounts a JOIN events USING (id) WHERE a.status = |",
                ["'draft'", "'in progress'"],
            ),
            (
                "SELECT * FROM accounts a, orders AS o WHERE o.status = |",
                ["'open'", "'paid'"],
            ),
            (
                "SELECT * FROM accounts, (SELECT 1) AS o WHERE accounts.status = |",
                ["'draft'", "'in progress'"],
            ),
            (
                "SELECT id, note FROM \"accounts\" WHERE id IS DISTINCT FROM NULL AND status = | \
                 ORDER BY id, note",
                ["'draft'", "'in progress'"],
            ),
        ] {
            assert_eq!(values(sql), wanted, "{sql}");
        }
    }

    #[test]
    fn no_enum_value_is_offered_until_every_relation_is_described() {
        let completions = with_choices(Engine::Postgres);
        let events = ("audit".to_string(), "events".to_string());
        completions.columns.borrow_mut().remove(&events);
        let sql = "SELECT * FROM orders JOIN events e ON true WHERE status = ";
        let (items, wanted) = completions.items(sql, sql.len());
        assert!(items.is_empty(), "`events` may have a `status` as well");
        assert_eq!(wanted, [events]);
    }

    #[test]
    fn enum_values_lead_the_columns_and_keywords_that_stay_offered() {
        let labels = |sql: &str| {
            with_choices(Engine::Postgres)
                .items(sql, sql.len())
                .0
                .into_iter()
                .map(|(_, candidate)| candidate.label)
                .collect::<Vec<_>>()
        };
        let offered = labels("SELECT * FROM accounts WHERE status = ");
        assert_eq!(offered[..3], ["'draft'", "'in progress'", "id"]);
        assert!(offered.contains(&"CASE".to_string()), "{offered:?}");
        // `IN` and `INTERSECT` are the better match for what is typed.
        let offered = labels("SELECT * FROM accounts WHERE status = in");
        assert_eq!(offered[0], "'in progress'");
        assert!(offered.contains(&"INTERSECT".to_string()), "{offered:?}");
    }

    #[test]
    fn accepting_an_enum_value_replaces_the_literal_and_nothing_else() {
        for (sql, wanted) in [
            ("status = |", "status = 'draft'"),
            ("status = dr| AND id = 1", "status = 'draft' AND id = 1"),
            // The quote the editor closes by itself.
            ("status = '|'", "status = 'draft'"),
            ("status = 'dr|'", "status = 'draft'"),
            ("status IN ('draft', '|')", "status IN ('draft', 'draft')"),
            // A caret inside a literal takes what is behind it too.
            (
                "status = 'dr|opped' AND id = 1",
                "status = 'draft' AND id = 1",
            ),
            ("status = '|draft'", "status = 'draft'"),
            (
                "status = 'in| progress' AND id = 1",
                "status = 'in progress' AND id = 1",
            ),
            // Nothing closes it.
            ("status = 'dr|", "status = 'draft'"),
            ("status = 'dr| AND id = 1", "status = 'draft' AND id = 1"),
            (
                "status = 'dr|opped AND id = 1",
                "status = 'draft' AND id = 1",
            ),
            ("status IN ('dr|)", "status IN ('draft')"),
            // The next quote opens another literal.
            (
                "status = 'dr| AND note = 'x'",
                "status = 'draft' AND note = 'x'",
            ),
            (
                "status = 'dr| AND note LIKE '%x'",
                "status = 'draft' AND note LIKE '%x'",
            ),
            ("status IN ('dr|, 'b')", "status IN ('draft', 'b')"),
            ("status = 'dr|::text||'x'", "status = 'draft'::text||'x'"),
            ("status='dr|/'x'", "status='draft'/'x'"),
            (
                "status = 'dr|;\nSELECT 'ä'",
                "status = 'draft';\nSELECT 'ä'",
            ),
            // Multi-byte text on every side of it, and in it.
            (
                "note = 'ü€' AND größe = 'gr|öß' AND note = '€'",
                "note = 'ü€' AND größe = 'groß' AND note = '€'",
            ),
            ("größe = 'gro|ß AND id = 1", "größe = 'groß' AND id = 1"),
            // A quote of the value's own, doubled, with the caret between.
            ("größe = 'it'|'s' AND id = 1", "größe = 'it''s' AND id = 1"),
            ("größe = 'x,| y' AND id = 1", "größe = 'x, y' AND id = 1"),
        ] {
            let start = "SELECT * FROM accounts WHERE ";
            assert_eq!(
                accepted(&format!("{start}{sql}")),
                Some(format!("{start}{wanted}")),
                "{sql}"
            );
        }
    }

    #[test]
    fn a_double_quoted_string_is_no_code_where_the_engine_reads_one() {
        let sql = "SELECT * FROM accounts WHERE id IN \
                   (SELECT account_id FROM orders WHERE note = \")\" AND status = |)";
        assert_eq!(values_on(Engine::MySql, sql), ["'open'", "'paid'"]);
        for (sql, offered) in [
            ("WHERE note = \"it's\" AND status = 'dr|'", true),
            ("WHERE note = \"it's status = 'dr|'", false),
            ("# old status = 'dr|'", false),
            ("# it's old\nWHERE status = 'dr|'", true),
        ] {
            let sql = format!("SELECT * FROM accounts {sql}");
            let wanted: &[&str] = if offered { &["'draft'"] } else { &[] };
            assert_eq!(values_on(Engine::MySql, &sql), wanted, "{sql}");
        }
        // A name on Postgres, and there no string.
        let sql = "SELECT * FROM accounts WHERE \"status\" = |";
        assert!(values_on(Engine::MySql, sql).is_empty());
        assert_eq!(values(sql), ["'draft'", "'in progress'"]);
    }

    #[test]
    fn an_alias_hides_the_name_of_its_table_from_an_enum_columns_qualifier() {
        let sql = "SELECT * FROM accounts AS orders WHERE EXISTS \
                   (SELECT 1 FROM orders AS o WHERE orders.status = |)";
        assert_eq!(values(sql), ["'draft'", "'in progress'"]);
        assert!(values("SELECT * FROM orders o WHERE orders.status = |").is_empty());
        // Any word behind `AS` is one, and where that is in doubt so is the
        // table.
        let sql = |inner: &str| {
            format!(
                "SELECT * FROM orders AS accounts WHERE EXISTS \
                 (SELECT 1 FROM accounts {inner} WHERE accounts.status = |)"
            )
        };
        assert_eq!(values(&sql("AS sample")), ["'open'", "'paid'"]);
        assert!(values(&sql("sample")).is_empty());
        // What opens the next clause or join is no alias.
        for (engine, behind) in [
            (Engine::Postgres, "FOR UPDATE"),
            (Engine::Postgres, "FETCH FIRST 1 ROW ONLY"),
            (Engine::Postgres, "WINDOW w AS ()"),
            (Engine::Postgres, "TABLESAMPLE SYSTEM (1)"),
            (Engine::Postgres, "NATURAL JOIN orders"),
            (Engine::MySql, "FORCE INDEX (x)"),
            (Engine::MySql, "LOCK IN SHARE MODE"),
            (Engine::DuckDb, "ANTI JOIN orders ON true"),
            (Engine::ClickHouse, "FINAL"),
        ] {
            let sql = format!("SELECT accounts.status = | FROM accounts {behind}");
            let wanted = ["'draft'", "'in progress'"];
            assert_eq!(values_on(engine, &sql), wanted, "{sql}");
        }
    }

    #[test]
    fn a_name_that_may_be_a_table_not_shown_offers_no_enum_values() {
        let shown = with_choices(Engine::Postgres);
        let other = shown.over("other", shown.columns.clone());
        let mut hiding = with_choices(Engine::Postgres);
        let mut catalog = (*hiding.catalog).clone();
        catalog.hidden_relations.insert(
            "audit".to_string(),
            vec![("Accounts".to_string(), RelationKind::Table)],
        );
        hiding.catalog = Arc::new(catalog);
        for (completions, relation, wanted) in [
            (&shown, "accounts", true),
            (&other, "accounts", false),
            (&other, "public.accounts", true),
            (&hiding, "accounts", false),
            (&hiding, "public.accounts", true),
        ] {
            let sql = format!("SELECT * FROM {relation} WHERE status = ");
            let (items, _) = completions.items(&sql, sql.len());
            let offered = items.iter().any(|item| item.1.label == "'draft'");
            assert_eq!(offered, wanted, "{sql}");
        }
    }

    #[test]
    fn an_escape_string_and_a_nested_comment_end_where_the_engine_ends_them() {
        let pg = Engine::Postgres;
        for (engine, sql, wanted) in [
            (pg, r"note = E'it\'s status = | more' AND id = 1", false),
            (pg, r"note = E'it\'s' AND status = 'dr|'", true),
            (Engine::DuckDb, r"note = e'it\'s' AND status = 'dr|'", true),
            // Only behind the prefix, which is no longer word's end.
            (pg, r"note = 'a\' AND status = 'dr|'", true),
            (pg, r"note = LIKE'a\' AND status = 'dr|'", true),
            (pg, "/* a /* b */ status = 'dr|' */ TRUE", false),
            (pg, "/* a /* b */ c */ status = 'dr|'", true),
            (pg, "status = /* old =|", false),
            (pg, "/* a /* b */ status =|", false),
            (Engine::MySql, "/* a /* b */ status = 'dr|'", true),
            (
                Engine::ClickHouse,
                "/* a /* b */ status = 'dr|' */ 1",
                false,
            ),
            (
                Engine::Oracle,
                "note = q'[it's status = |]' AND id = 1",
                false,
            ),
            (Engine::Oracle, "note = q'[it's]' AND status = 'dr|'", true),
            (Engine::Oracle, "note = nq'!it's!' AND status = 'dr|'", true),
            (Engine::Databricks, r"note = r'a\' AND status = 'dr|'", true),
            (
                Engine::Databricks,
                r#"note = r"a\" AND status = 'dr|'"#,
                true,
            ),
        ] {
            let sql = format!("SELECT * FROM accounts WHERE {sql}");
            assert_eq!(!values_on(engine, &sql).is_empty(), wanted, "{sql}");
        }
    }

    #[test]
    fn an_enum_columns_qualifier_is_found_across_space_and_told_apart_by_case() {
        let inner = |from: &str, column: &str| {
            format!(
                "SELECT a.id FROM accounts a WHERE EXISTS \
                 (SELECT 1 FROM {from} WHERE {column} = |)"
            )
        };
        for column in [
            "a. status",
            "a .status",
            "a./* b */status",
            "a -- b\n . status",
        ] {
            let sql = inner("orders o", column);
            assert_eq!(values(&sql), ["'draft'", "'in progress'"], "{sql}");
        }
        for from in [
            "public . orders o",
            "public. orders o",
            "public./**/orders o",
        ] {
            let sql = inner(from, "o.status");
            assert_eq!(values(&sql), ["'open'", "'paid'"], "{sql}");
        }
        // A dot still waiting for its name takes no keyword for it.
        let sql = "SELECT o. FROM orders o WHERE o.status = |";
        assert_eq!(values(sql), ["'open'", "'paid'"]);
        // Which one is meant, or whether it is one read here at all, is open.
        for from in [
            "orders AS \"A\"",
            "orders A",
            "(orders a JOIN audit.events e ON true)",
            "unnest(x) WITH ORDINALITY AS a",
            "ONLY orders a",
        ] {
            let sql = inner(from, "a.status");
            assert!(values(&sql).is_empty(), "{sql}");
        }
        for sql in [
            "SELECT * FROM accounts A WHERE EXISTS (SELECT 1 FROM orders AS \"A\" WHERE A.status = |)",
            "SELECT * FROM accounts a WHERE EXISTS (SELECT 1 FROM orders AS \"A\" WHERE A.status = |)",
            "SELECT * FROM accounts JOIN orders AS \"Accounts\" ON true WHERE accounts.status = |",
            "SELECT * FROM orders WHERE other.public.orders.status = |",
        ] {
            assert!(values(sql).is_empty(), "{sql}");
        }
        for sql in [
            "SELECT * FROM \"accounts\" A WHERE a.\"status\" = |",
            "SELECT * FROM Accounts WHERE STATUS = |",
            "SELECT * FROM \"accounts\" WHERE \"accounts\".\"id\" IN \
             (SELECT \"accounts\".\"id\" FROM \"accounts\" WHERE \"accounts\".\"status\" = |)",
            "SELECT * FROM orders WHERE id IN (SELECT id FROM accounts WHERE STATUS = |)",
            "WITH recent AS (SELECT * FROM accounts WHERE STATUS = |) SELECT * FROM recent",
            "SELECT * FROM accounts WHERE (accounts = 'x' OR accounts.status = |)",
            "SELECT * FROM accounts a WHERE EXISTS (SELECT 1 FROM \"order items\" WHERE a.status = |)",
        ] {
            assert_eq!(values(sql), ["'draft'", "'in progress'"], "{sql}");
        }
    }

    #[test]
    fn an_enum_column_an_outer_query_spells_in_another_case_is_not_taken_for_this_one() {
        let completions = with_choices(Engine::Postgres);
        let key = ("public".to_string(), "orders".to_string());
        if let Some(ColumnState::Loaded(orders)) = completions.columns.borrow_mut().get_mut(&key) {
            orders.columns.push("Note".to_string());
            let values = vec!["read".to_string()];
            orders.choices.insert("Note".to_string(), values);
        }
        // `accounts` has a `note`, which `Note` is on some engines.
        for (outer, wanted) in [("accounts", false), ("audit.events", true)] {
            let sql =
                format!("SELECT * FROM {outer} WHERE EXISTS (SELECT 1 FROM orders WHERE Note = ");
            let (items, _) = completions.items(&sql, sql.len());
            let offered = items.iter().any(|(_, value)| value.label == "'read'");
            assert_eq!(offered, wanted, "{sql}");
        }
        // A dot in a quoted name is no qualifier's.
        assert_eq!(
            code("\"Ref. a\" . \"b .c\"", Engine::Postgres),
            "\"Ref. a\".\"b .c\""
        );
    }

    #[test]
    fn a_table_behind_a_straight_join_has_its_enum_values_offered() {
        for sql in [
            "SELECT * FROM audit.events STRAIGHT_JOIN orders WHERE mark = |",
            "SELECT STRAIGHT_JOIN * FROM orders WHERE mark = |",
            "SELECT DISTINCT STRAIGHT_JOIN id FROM orders WHERE mark = |",
        ] {
            assert!(!values_on(Engine::MySql, sql).is_empty(), "{sql}");
        }
    }

    #[test]
    fn a_table_whose_columns_an_alias_renames_offers_no_enum_values() {
        for sql in [
            "SELECT * FROM accounts AS a(status, other) WHERE a.status = |",
            "SELECT * FROM accounts a (status, other) WHERE status = |",
            "SELECT * FROM accounts \"a\"(status, other) WHERE status = |",
            "SELECT * FROM accounts a WHERE EXISTS \
             (SELECT 1 FROM (SELECT 1) AS a(status) WHERE a.status = |)",
            "SELECT * FROM accounts a WHERE EXISTS \
             (SELECT 1 FROM f(1) AS a(status) WHERE a.status = |)",
        ] {
            assert!(values(sql).is_empty(), "{sql}");
        }
        // What opens a clause is no alias, nor is what stands before a decimal.
        for (engine, sql) in [
            (Engine::ClickHouse, "PREWHERE (id = 1) AND status = |"),
            (Engine::DuckDb, "TABLESAMPLE (10 PERCENT) WHERE status = |"),
            (Engine::ClickHouse, "SAMPLE .1 WHERE accounts.status = |"),
        ] {
            let sql = format!("SELECT * FROM accounts {sql}");
            assert_eq!(
                values_on(engine, &sql),
                ["'draft'", "'in progress'"],
                "{sql}"
            );
        }
        // An `INSERT`'s list renames nothing.
        let sql = "INSERT INTO accounts AS a (id, status) VALUES (1, 'draft') \
                   ON CONFLICT (id) DO UPDATE SET status = |";
        assert_eq!(values(sql), ["'draft'", "'in progress'"]);
    }

    #[test]
    fn an_enum_value_typed_without_its_quote_is_matched_as_it_stands() {
        let sql = "SELECT * FROM orders WHERE mark = US$|";
        assert_eq!(values(sql), ["'US$'"]);
        // The value still leads what else matches.
        let sql = "SELECT * FROM accounts WHERE status = in";
        let (items, _) = with_choices(Engine::Postgres).items(sql, sql.len());
        assert_eq!(items[0].1.label, "'in progress'");
        assert!(items.len() > 1);
    }

    #[test]
    fn a_quoted_name_is_read_whole_whatever_it_holds() {
        for (engine, name) in [
            (Engine::MySql, "`#`"),
            (Engine::MySql, "`a\"b`"),
            (Engine::MySql, "`it's`"),
            (Engine::MySql, "`a -- b`"),
            (Engine::MySql, "`a``#`"),
            (Engine::ClickHouse, r"`a\`#`"),
            (Engine::ClickHouse, "\"#\""),
            (Engine::Postgres, "\"it's\""),
            (Engine::Postgres, "\"a /* b\""),
            (Engine::Postgres, "\"total (chf\""),
        ] {
            let sql = format!("SELECT 1 AS {name} FROM accounts WHERE status = 'dr|'");
            assert_eq!(values_on(engine, &sql), ["'draft'"], "{sql}");
            let sql = format!("SELECT 1 AS {name} FROM accounts WHERE sta|");
            let at = sql.find('|').unwrap();
            let (items, _) = with_choices(engine).items(&sql.replace('|', ""), at);
            assert!(items.iter().any(|item| item.1.label == "status"), "{sql}");
        }
        let labels = |engine, sql: &str| {
            let at = sql.find('|').expect("the test must mark the caret");
            let (items, _) = with_choices(engine).items(&sql.replace('|', ""), at);
            items
                .into_iter()
                .map(|(_, item)| item.label)
                .collect::<Vec<_>>()
        };
        // A name is completed inside one, and no value.
        let sql = "SELECT count(*) AS \"n (status = |)\" FROM accounts";
        assert!(labels(Engine::Postgres, sql).is_empty());
        let sql = "SELECT \"sta|\" FROM accounts";
        assert!(labels(Engine::Postgres, sql).contains(&"status".to_string()));
        // A stray quote is none, and hides no literal or comment behind it.
        for (engine, sql) in [
            (
                Engine::MySql,
                "SELECT ` FROM accounts # old\nWHERE id = 1 # status = 'dr|' `",
            ),
            (
                Engine::Postgres,
                "SELECT \"id FROM accounts WHERE id = 'acc|' AND \"id\" = 1",
            ),
        ] {
            assert!(labels(engine, sql).is_empty(), "{sql}");
        }
        let sql = "SELECT [5\" pipe] FROM accounts WHERE id = '3\"' AND sta|";
        assert!(labels(Engine::SqlServer, sql).contains(&"status".to_string()));
        let sql = "SELECT [5\" pipe], count(*) FROM accounts a WHERE a.sta| = [3\" pipe]";
        assert!(labels(Engine::SqlServer, sql).contains(&"status".to_string()));
    }

    #[test]
    fn a_table_of_another_database_offers_no_enum_values() {
        let offered = |own: Option<&str>, sql: &str| {
            let mut completions = with_choices(Engine::DuckDb);
            let mut catalog = (*completions.catalog).clone();
            catalog.database = own.map(str::to_string);
            completions.catalog = Arc::new(catalog);
            let at = sql.find('|').expect("the test must mark the caret");
            let (items, _) = completions.items(&sql.replace('|', ""), at);
            items.iter().any(|item| item.1.label == "'draft'")
        };
        let bare = "SELECT * FROM other.public.accounts WHERE status = |";
        let aliased = "SELECT * FROM other.public.accounts a WHERE a.status = |";
        for sql in [bare, aliased] {
            assert!(!offered(None, sql), "{sql}");
            assert!(!offered(Some("main"), sql), "{sql}");
            assert!(offered(Some("other"), sql), "{sql}");
        }
        assert!(offered(
            Some("main"),
            "SELECT * FROM public.accounts WHERE status = |"
        ));
        // A raw filter on another database's table reads that one's columns.
        let mut own = with_choices(Engine::DuckDb);
        let mut catalog = (*own.catalog).clone();
        catalog.database = Some("main".to_string());
        own.catalog = Arc::new(catalog);
        let other = own.over("other", own.columns.clone());
        for (completions, database, wanted) in [
            (&own, "main", true),
            (&own, "other", false),
            (&other, "main", false),
            (&other, "other", true),
        ] {
            let sql = format!("SELECT * FROM {database}.public.accounts WHERE status = ");
            let (items, _) = completions.items(&sql, sql.len());
            let offered = items.iter().any(|item| item.1.label == "'draft'");
            assert_eq!(offered, wanted, "{sql}");
        }
    }

    #[test]
    fn two_columns_that_differ_only_in_case_offer_no_enum_values() {
        let completions = with_choices(Engine::Postgres);
        let key = ("public".to_string(), "accounts".to_string());
        if let Some(ColumnState::Loaded(described)) = completions.columns.borrow_mut().get_mut(&key)
        {
            described.columns.push("Status".to_string());
        }
        let sql = "SELECT * FROM accounts WHERE status = '";
        assert!(completions.items(sql, sql.len()).0.is_empty());
    }

    #[test]
    fn a_raw_filter_offers_no_enum_value_of_several_lines() {
        let schema = with_choices(Engine::Postgres);
        let key = ("public".to_string(), "accounts".to_string());
        if let Some(ColumnState::Loaded(described)) = schema.columns.borrow_mut().get_mut(&key) {
            let values = vec!["one".to_string(), "two\nlines".to_string()];
            described.choices.insert("status".to_string(), values);
        }
        let bar = FilterCompletions::new(Syntax::Sql, Rc::new(schema), key).unwrap();
        let text = "status = '";
        let (items, _) = bar.items(text, text.len(), CompletionTriggerKind::TRIGGER_CHARACTER);
        let labels = items.into_iter().map(|(_, candidate)| candidate.label);
        assert_eq!(labels.collect::<Vec<_>>(), ["'one'"]);
    }

    #[test]
    fn what_is_typed_of_an_enum_value_is_matched_as_it_stands() {
        // Each of these is an operator where the palette's matcher reads it.
        for (typed, wanted) in [
            ("US$", "'US$'"),
            ("!b", "'!bang'"),
            ("^h", "'^hat'"),
            ("''9", "'''90s'"),
        ] {
            let sql = format!("SELECT * FROM orders WHERE mark = '{typed}|'");
            assert_eq!(values(&sql), [wanted], "{sql}");
        }
    }

    #[test]
    fn no_enum_edit_inside_a_dollar_quoted_text_value() {
        for sql in [
            "UPDATE accounts SET note = $$old status = | here$$ WHERE id = 1",
            "UPDATE accounts SET note = $msg$old status = | here$msg$ WHERE id = 1",
            "UPDATE accounts SET note = $msg$old status = 'dr|'",
            "SELECT * FROM accounts WHERE note = $α$it's $$ status = | here$α$",
            "SELECT * FROM accounts WHERE note = $msg$ $MSG$ status = | $msg$",
        ] {
            assert!(values(sql).is_empty(), "{sql}");
        }
    }

    #[test]
    fn a_dollar_quoted_routine_still_offers_names() {
        assert!(labels("SELECT $$SELECT * FROM acc|$$").is_empty());
        assert!(labels("SELECT /* DO */ $$SELECT * FROM acc|$$").is_empty());
        assert!(labels("SELECT language plpgsql $$SELECT * FROM acc|$$").is_empty());
        assert!(
            values("DO LANGUAGE plpgsql $$ SELECT * FROM accounts WHERE status = |; $$").is_empty()
        );
        assert!(values("DO /* task */ $$ SELECT * FROM accounts WHERE status = | $$").is_empty());
        for sql in [
            "DO $$ BEGIN SELECT * FROM acc|; END $$",
            "DO /* task */ $$ BEGIN SELECT * FROM acc|; END $$",
            "DO LANGUAGE plpgsql $$ BEGIN PERFORM 1 FROM acc|; END $$",
            "DO /* task */ LANGUAGE -- name\n \"plpgsql\" $body$ SELECT * FROM acc| $body$",
            "DO LANGUAGE 'plpgsql' /* task */ $$ SELECT * FROM acc| $$",
            "DO -- task\n /* nested /* note */ */ $$ SELECT * FROM acc| $$",
            "CREATE FUNCTION f() RETURNS int AS -- body\n $q$ SELECT id FROM acc| $q$ LANGUAGE sql",
            "CREATE FUNCTION f() RETURNS int AS $body$ SELECT id FROM acc| $body$ LANGUAGE sql",
        ] {
            assert!(labels(sql).iter().any(|label| label == "accounts"), "{sql}");
        }
    }

    #[test]
    fn an_apostrophe_in_a_previous_statement_cannot_expose_a_text_value() {
        let sql = "SELECT $$it's$$; UPDATE accounts SET note = 'old status = | here' WHERE id = 1";
        assert!(values(sql).is_empty());
        let wanted = ["'draft'", "'in progress'"];
        for sql in [
            "SELECT $$it's$$; SELECT * FROM accounts WHERE status = |",
            "SELECT * FROM accounts WHERE note = $a$it's $b$ from orders$a$ AND status = |",
            "SELECT price$usd$ FROM accounts WHERE id = $1 AND status = |",
        ] {
            assert_eq!(values(sql), wanted, "{sql}");
        }
        let sql = "SELECT $$, status = | FROM accounts";
        assert_eq!(values_on(Engine::MySql, sql), wanted);
    }

    #[test]
    fn no_enum_edit_in_front_of_an_existing_assignment_value() {
        for rhs in [
            "DEFAULT",
            "NULL",
            "$1",
            "/* keep */ 'draft'",
            "-- keep\n DEFAULT",
            "lower(note)",
            "LEFT('draft', 5)::ast",
            "right /* keep */ ('draft', 5)::ast",
            "(SELECT status FROM orders)",
        ] {
            let sql = format!("UPDATE accounts SET status = | {rhs} WHERE id = 1");
            assert!(values(&sql).is_empty(), "{sql}");
        }
        let joined = "SELECT * FROM accounts a JOIN orders o ON a.status = | LEFT OUTER JOIN audit.events e ON true";
        assert_eq!(values(joined), ["'draft'", "'in progress'"]);
        assert_eq!(
            accepted("UPDATE accounts SET status = | /* keep */ WHERE id = 1").as_deref(),
            Some("UPDATE accounts SET status = 'draft' /* keep */ WHERE id = 1"),
        );
    }

    #[test]
    fn enum_values_are_offered_before_joins_but_not_calls() {
        for join in [
            "ANTI JOIN audit.events e ON true",
            "semi /* keep */ join audit.events e ON true",
            "ASOF LEFT JOIN audit.events e ON a.id >= e.id",
            "POSITIONAL JOIN audit.events e",
        ] {
            let sql = format!("SELECT * FROM accounts a JOIN orders o ON a.status = | {join}");
            assert_eq!(
                values_on(Engine::DuckDb, &sql),
                ["'draft'", "'in progress'"],
                "{sql}"
            );
        }
        for rhs in [
            "anti(note)",
            "semi",
            "ANTI /* keep */ (note)",
            "asof(note)",
            "positional",
        ] {
            let sql = format!("SELECT * FROM accounts WHERE status = | {rhs}");
            assert!(values_on(Engine::DuckDb, &sql).is_empty(), "{sql}");
        }
    }

    #[test]
    fn a_postfix_is_predicate_leaves_room_for_the_missing_value() {
        for predicate in ["IS TRUE", "IS NULL", "IS NOT NULL", "/*keep*/ IS NOT FALSE"] {
            let sql = format!("SELECT status = | {predicate} FROM accounts");
            assert_eq!(accepted(&sql), Some(sql.replace('|', "'draft'")), "{sql}");
            assert_eq!(
                values_on(Engine::DuckDb, &sql),
                ["'draft'", "'in progress'"]
            );
        }
        for value in ["NULL", "'draft'", "$1", "other_column"] {
            let sql = format!("SELECT status = | {value} IS NULL FROM accounts");
            assert!(values(&sql).is_empty(), "{sql}");
        }
    }

    #[test]
    fn a_postfix_cast_leaves_room_for_the_value_it_casts() {
        for suffix in ["::ast", " ::ast", " /* cast */ ::ast"] {
            let sql = format!("UPDATE accounts SET status = |{suffix} WHERE id = 1");
            assert_eq!(accepted(&sql), Some(sql.replace('|', "'draft'")), "{sql}");
            assert_eq!(
                values_on(Engine::DuckDb, &sql),
                ["'draft'", "'in progress'"]
            );
            assert!(values_on(Engine::MySql, &sql).is_empty());
        }
        for suffix in [":parameter", "DEFAULT::ast", "$1::ast", "'draft'::ast"] {
            let sql = format!("UPDATE accounts SET status = | {suffix}");
            assert!(values(&sql).is_empty(), "{sql}");
        }
    }

    #[test]
    fn a_comment_can_separate_an_enum_value_from_the_next_clause() {
        let sql = "UPDATE accounts SET status =|--1";
        assert_eq!(values(sql), ["'draft'", "'in progress'"]);
        for engine in [Engine::MySql, Engine::MariaDb] {
            assert!(values_on(engine, sql).is_empty());
            assert_eq!(
                values_on(engine, "UPDATE accounts SET status =|-- 1"),
                ["'draft'", "'in progress'"]
            );
        }
        for suffix in ["/* keep */", "-- keep\nAND id = 1", "/* keep */AND id = 1"] {
            let sql = format!("SELECT * FROM accounts WHERE status =|{suffix}");
            assert_eq!(accepted(&sql), Some(sql.replace('|', "'draft'")), "{sql}");
        }
        for suffix in [
            "-1",
            "/2",
            "/* keep */DEFAULT",
            "-- keep\n'draft'",
            "/* open",
        ] {
            let sql = format!("UPDATE accounts SET status =|{suffix}");
            assert!(values(&sql).is_empty(), "{sql}");
        }
    }

    #[test]
    fn qualify_leaves_room_for_a_value_only_where_it_opens_a_clause() {
        let sql = "SELECT * FROM accounts WHERE status = | QUALIFY row_number() OVER () = 1";
        for engine in [
            Engine::DuckDb,
            Engine::Snowflake,
            Engine::ClickHouse,
            Engine::Databricks,
        ] {
            assert_eq!(values_on(engine, sql), ["'draft'", "'in progress'"]);
        }
        let sql = "SELECT * FROM accounts WHERE status = | QUALIFY /* keep */ (rank() OVER () = 1)";
        assert_eq!(
            values_on(Engine::ClickHouse, sql),
            ["'draft'", "'in progress'"]
        );
        for suffix in ["", " = 1", " AND id = 1", " ORDER BY id", " FORMAT JSON"] {
            let sql = format!("SELECT * FROM accounts WHERE status = | qualify{suffix}");
            assert!(values(&sql).is_empty(), "{sql}");
            assert!(values_on(Engine::ClickHouse, &sql).is_empty(), "{sql}");
        }
    }

    #[test]
    fn enum_values_are_offered_before_query_options_but_not_calls_or_columns() {
        for clause in [
            "FORMAT JSON",
            "FORMAT Null",
            "FORMAT Values;",
            "FORMAT Null SETTINGS max_threads = 1",
            "FORMAT Values /* keep */ SETTINGS `max_threads` = 1",
            "FORMAT `JSON`",
            "settings /* keep */ max_threads = 1",
        ] {
            let sql = format!("SELECT * FROM accounts WHERE status = | {clause}");
            assert_eq!(
                values_on(Engine::ClickHouse, &sql),
                ["'draft'", "'in progress'"],
                "{sql}"
            );
            assert!(values(&sql).is_empty(), "{sql}");
        }
        for rhs in [
            "format('draft')",
            "FORMAT /* keep */ ('draft')",
            "format",
            "format FORMAT JSON",
            "format AND settings = 'draft'",
            "format SETTINGS max_threads = 1",
            "settings SETTINGS max_threads = 1",
            "settings AND id = 1",
            "DEFAULT",
        ] {
            let sql = format!("SELECT * FROM accounts WHERE status = | {rhs}");
            assert!(values_on(Engine::ClickHouse, &sql).is_empty(), "{sql}");
        }
    }

    #[test]
    fn grouped_joins_and_routine_bodies_keep_their_ordinary_column_bindings() {
        for sql in [
            "SELECT a.| FROM (accounts a JOIN orders o ON o.account_id = a.id)",
            "SELECT a.| FROM (accounts a JOIN orders o ON o.account_id = a.id) JOIN audit.events() e ON true",
            "DO LANGUAGE plpgsql $$ BEGIN SELECT count(*) FROM accounts a WHERE a.|; END $$",
            "CREATE FUNCTION f() RETURNS int AS $$ SELECT count(*) FROM accounts a WHERE a.| $$ LANGUAGE sql",
        ] {
            assert!(labels(sql).iter().any(|label| label == "email"), "{sql}");
        }
    }

    #[test]
    fn only_real_sources_bind_column_names() {
        for sql in [
            "SELECT o.| FROM accounts WHERE note = 'from orders o'",
            "SELECT o.| FROM accounts WHERE note = $$from orders o$$",
            "SELECT o.| /* FROM orders o */ FROM accounts",
            "SELECT o.| -- FROM orders o\n FROM accounts",
        ] {
            assert!(labels(sql).is_empty(), "{sql}");
        }
        let rows = "($$a$$),".repeat(4_000);
        let sql = format!("INSERT INTO accounts(note) VALUES {rows}($$b$$)");
        let clean = code_with_routines(&sql, Engine::Postgres, true);
        assert_eq!(clean.matches("('')").count(), 4_001);
    }

    #[test]
    fn batch_separators_in_nested_comments_do_not_hide_sources() {
        for sql in [
            "SELECT a.| /* a /* b */\nGO\n*/ FROM accounts a",
            "SELECT a.| /* a /* b */\nGO 2\n; ' */ FROM [accounts] a",
            "SELECT /* α /* β */\nGO\n; */ a.| FROM accounts a\nGO\nSELECT * FROM orders a",
        ] {
            let fields = labels_on(Engine::SqlServer, sql);
            assert!(fields.iter().any(|s| s == "email"), "{sql}");
            assert!(!fields.iter().any(|s| s == "total"), "{sql}");
        }
    }

    #[test]
    fn queries_in_a_procedure_have_their_own_aliases() {
        for sql in [
            "CREATE PROC [p] AS SELECT a.id FROM accounts a; SELECT a.| FROM orders a",
            "CREATE PROC p AS SELECT a.id FROM accounts a; SELECT a.| FROM orders a",
            "CREATE PROC p AS SELECT a.id FROM accounts a; SELECT a.| FROM orders a WHERE note = '['",
            "CREATE PROC [p] AS BEGIN SELECT a.id FROM accounts a; SELECT a.| FROM [orders] a; END",
            "BEGIN SELECT a.id FROM accounts a; SELECT a.| FROM orders a WHERE note = '['; END",
            "BEGIN SELECT a.id FROM accounts a; SELECT a.|, [x]];b], ';' /* ; */ FROM orders a; END",
            "SELECT * FROM accounts a\nGO\nSELECT a.| FROM orders a",
            "SELECT a.id FROM accounts a\nSELECT a.| FROM orders a",
            "SELECT a.id FROM accounts a -- still separate\nSELECT a.| FROM [orders] a",
        ] {
            let fields = labels_on(Engine::SqlServer, sql);
            assert!(fields.iter().any(|s| s == "total"), "{sql}");
            assert!(!fields.iter().any(|s| s == "email"), "{sql}");
        }
    }

    #[test]
    fn brackets_protect_a_names_own_quotes_and_comments() {
        for sql in [
            "SELECT a.|, [a--b] FROM accounts a",
            "SELECT a.|, [a]]--b] FROM accounts a",
            "SELECT a.|, [a]];b] FROM accounts a; SELECT * FROM orders",
            "SELECT [a]]--b], a.| FROM accounts a",
            "SELECT [a/*b] FROM [accounts] [a] WHERE a.|",
            "SELECT [it's] FROM accounts a WHERE a.|",
        ] {
            assert!(
                labels_on(Engine::SqlServer, sql)
                    .iter()
                    .any(|s| s == "email"),
                "{sql}"
            );
        }
        assert!(
            labels_on(
                Engine::SqlServer,
                "SELECT o.|, [from orders o] FROM accounts a"
            )
            .is_empty()
        );
        assert!(values_on(Engine::SqlServer, "SELECT [status = |] FROM accounts").is_empty());
        assert!(values("SELECT * FROM accounts WHERE status = ANY(ARRAY[|])").is_empty());
    }

    #[test]
    fn a_single_table_hint_keeps_the_tables_columns() {
        for sql in [
            "SELECT accounts.| FROM accounts (NOLOCK)",
            "SELECT a.| FROM accounts AS a ( readuncommitted )",
            "SELECT a.| FROM accounts a (TABLOCK)",
            "SELECT a.| FROM accounts a WITH (NOLOCK)",
        ] {
            assert!(
                labels_on(Engine::SqlServer, sql)
                    .iter()
                    .any(|s| s == "email"),
                "{sql}"
            );
        }
        assert!(labels("SELECT accounts.| FROM accounts(nolock)").is_empty());
        for sql in [
            "SELECT accounts.| FROM accounts(1)",
            "SELECT a.| FROM accounts a (id, address)",
        ] {
            assert!(labels_on(Engine::SqlServer, sql).is_empty(), "{sql}");
        }
    }

    #[test]
    fn table_functions_do_not_inherit_columns_or_keys_from_a_table_of_the_same_name() {
        for sql in [
            "SELECT a.| FROM accounts() a",
            "SELECT accounts.| FROM accounts()",
            "SELECT orders.| FROM accounts() AS orders",
            "SELECT orders.| FROM accounts(lower('x')) AS orders",
            "SELECT orders.| FROM accounts() WITH ORDINALITY AS orders",
            "SELECT orders.| FROM accounts(1) WITH /* index */ ordinality orders",
            "SELECT orders.| FROM orders o JOIN LATERAL accounts(o.id) AS orders ON true",
            "SELECT orders.| FROM accounts a, accounts(1) AS orders",
            "SELECT orders.| FROM (accounts a JOIN accounts(1) AS orders ON true)",
            "CREATE FUNCTION f() RETURNS int AS $$ SELECT count(*) FROM accounts(1) AS orders WHERE orders.| $$ LANGUAGE sql",
        ] {
            assert!(labels(sql).is_empty(), "{sql}");
        }
        for sql in [
            "SELECT em| FROM accounts()",
            "SELECT em| FROM accounts /* call */ (1)",
        ] {
            assert!(!labels(sql).iter().any(|label| label == "email"), "{sql}");
            let offset = sql.find('|').unwrap();
            let (_, wanted) = detached(schemas(), &[]).items(&sql.replace('|', ""), offset);
            assert!(wanted.is_empty(), "{sql}");
        }
        for sql in [
            "SELECT o.| FROM accounts() a JOIN orders o ON true",
            "SELECT orders.| FROM accounts('orders') f JOIN orders ON true",
        ] {
            assert!(labels(sql).iter().any(|label| label == "total"), "{sql}");
        }
        let sql = "SELECT accounts.| FROM accounts(1) f JOIN accounts ON true";
        assert!(labels(sql).iter().any(|label| label == "email"));
        assert!(
            shop()
                .joins("SELECT * FROM orders() o JOIN ", &mut Vec::new())
                .is_empty()
        );
    }

    #[test]
    fn a_complete_clause_after_an_enum_leaves_room_for_its_value() {
        for engine in [Engine::MySql, Engine::MariaDb] {
            for sql in [
                "INSERT INTO accounts SET status = | ON DUPLICATE KEY UPDATE note = 'existing'",
                "INSERT INTO accounts SET status = | ON /* keep */ DUPLICATE KEY UPDATE note = 'x'",
                "SELECT * FROM accounts WHERE status = | COLLATE utf8mb4_bin",
                "SELECT * FROM accounts WHERE status = | LOCK IN SHARE MODE",
                "SELECT * FROM accounts WHERE status = | LOCK IN /* keep */ SHARE MODE",
            ] {
                assert_eq!(
                    accepted_on(engine, sql),
                    Some(sql.replace('|', "'draft'")),
                    "{sql}"
                );
            }
            for suffix in [
                "ON",
                "ON DUPLICATE KEY",
                "LOCK IN SHARE",
                "LOCK(id)",
                "COLLATE(id)",
                "DEFAULT ON DUPLICATE KEY UPDATE note = 'x'",
                "note COLLATE utf8mb4_bin",
            ] {
                let sql = format!("SELECT * FROM accounts WHERE status = | {suffix}");
                assert!(values_on(engine, &sql).is_empty(), "{sql}");
            }
        }
        assert!(values("SELECT * FROM accounts WHERE status = | LOCK IN SHARE MODE").is_empty());
    }

    #[test]
    fn partition_selection_precedes_the_alias_and_keeps_the_table_columns() {
        for engine in [Engine::MySql, Engine::MariaDb] {
            for sql in [
                "SELECT accounts.| FROM accounts PARTITION (p0)",
                "SELECT a.| FROM accounts PARTITION (p0) a",
                "SELECT orders.| FROM accounts PARTITION (p0, p1) AS orders",
            ] {
                let fields = labels_on(engine, sql);
                assert!(fields.iter().any(|s| s == "email"), "{sql}");
                assert!(!fields.iter().any(|s| s == "total"), "{sql}");
            }
            let sql = "SELECT * FROM accounts PARTITION (p0) AS a WHERE a.status = |";
            assert_eq!(values_on(engine, sql), ["'draft'", "'in progress'"]);
            assert!(labels_on(engine, "SELECT a.| FROM accounts(1) AS a").is_empty());
        }
        assert!(labels("SELECT accounts.| FROM accounts partition (p0)").is_empty());
        assert!(labels("SELECT a.| FROM accounts AS a (id, address)").is_empty());
    }

    #[test]
    fn a_straight_join_can_follow_an_enum_value() {
        let sql = "SELECT * FROM accounts a JOIN orders o ON a.status = | STRAIGHT_JOIN audit.events e ON true";
        for engine in [Engine::MySql, Engine::MariaDb] {
            assert_eq!(values_on(engine, sql), ["'draft'", "'in progress'"]);
        }
        assert!(values(sql).is_empty());
    }

    #[test]
    fn a_negated_qualify_predicate_leaves_room_for_an_enum_value() {
        let sql = "SELECT * FROM accounts WHERE status = | QUALIFY NOT (row_number() OVER () > 1)";
        assert_eq!(values_on(Engine::DuckDb, sql), ["'draft'", "'in progress'"]);
        for rhs in [
            "qualify NOT IN ('draft')",
            "qualify NOT LIKE 'x'",
            "qualify NOT BETWEEN 1 AND 2",
        ] {
            let sql = format!("SELECT * FROM accounts WHERE status = | {rhs}");
            assert!(values_on(Engine::ClickHouse, &sql).is_empty(), "{sql}");
        }
    }

    #[test]
    fn a_table_function_does_not_inherit_the_choices_of_a_table_with_its_name() {
        // A function accounts() returning SETOF orders has orders.status.
        let sql = "SELECT * FROM accounts() a WHERE a.status = |";
        assert!(values(sql).is_empty());
    }

    #[test]
    fn a_literal_whose_end_is_in_doubt_is_left_alone() {
        // The quote may close this literal or open the next one.
        for sql in [
            "status = 'dr| AND note = ' x'",
            "status = 'in| prog' AND id = 1",
            // A keyword right behind the closing quote.
            "status = 'in| progress'AND id = 1",
            "status = 'in| progress!'OR id = 1",
            "status = 'dr| 'AND id = 1",
            "status = 'dr| - 'AND id = 1",
            // The next one's opening quote, right behind the caret.
            "status IN ('|'draft')",
            "status IN ('dr|'draft', 'x')",
            // The one behind the caret would double the value's own.
            "status = '|''",
        ] {
            let sql = format!("SELECT * FROM accounts WHERE {sql}");
            assert_eq!(accepted(&sql), None, "{sql}");
        }
    }

    #[test]
    fn an_enum_value_is_spelled_as_the_engine_writes_a_literal() {
        for (engine, table, wanted) in [
            (
                Engine::Postgres,
                "\"accounts\"",
                ["'groß'", "'it''s'", r"'a\b'", "'x, y'"],
            ),
            (
                Engine::DuckDb,
                "accounts",
                ["'groß'", "'it''s'", r"'a\b'", "'x, y'"],
            ),
            (
                Engine::MySql,
                "`accounts`",
                ["'groß'", "'it''s'", r"'a\\b'", "'x, y'"],
            ),
            (
                Engine::ClickHouse,
                "`accounts`",
                ["'groß'", "'it''s'", r"'a\\b'", "'x, y'"],
            ),
        ] {
            let sql = format!("SELECT * FROM {table} WHERE größe = |");
            assert_eq!(values_on(engine, &sql), wanted, "{engine:?}");
        }
        // `"…"` is a name to one and a string to the other.
        let quoted = "SELECT * FROM accounts WHERE \"status\" = |";
        assert!(values_on(Engine::MySql, quoted).is_empty());
        let quoted = "SELECT * FROM accounts WHERE `status` = |";
        assert_eq!(values_on(Engine::MySql, quoted).len(), 2);
    }

    #[test]
    fn a_backslash_is_read_as_the_engine_reads_it() {
        let start = "SELECT * FROM accounts WHERE";
        // To MySQL the first literal ends after `s`, and to Postgres in front
        // of it.
        let sql = format!(r"{start} note = 'it\'s' AND status = '|'");
        assert_eq!(
            accepted_on(Engine::MySql, &sql),
            Some(format!(r"{start} note = 'it\'s' AND status = 'draft'"))
        );
        assert_eq!(accepted_on(Engine::Postgres, &sql), None);
        let sql = format!(r"{start} note = 'C:\' AND status = '|'");
        assert_eq!(
            accepted_on(Engine::Postgres, &sql),
            Some(format!(r"{start} note = 'C:\' AND status = 'draft'"))
        );
        // The value's own backslash, doubled, with the caret between.
        let sql = format!(r"{start} größe = 'a\|\b' AND id = 1");
        assert_eq!(
            accepted_on(Engine::MySql, &sql),
            Some(format!(r"{start} größe = 'a\\b' AND id = 1"))
        );
    }

    #[test]
    fn a_line_comment_suppresses_to_the_end_of_the_line() {
        assert!(labels("-- pick the acc|\nSELECT 1").is_empty());
        assert!(!labels("-- a note\nSELECT * FROM acc|").is_empty());
    }

    #[test]
    fn a_relation_the_table_list_hides_is_not_offered_though_its_record_is_kept() {
        let shown = crate::db::Include::default()
            .with_tables(vec![crate::db::TableFilter {
                database: None,
                schema: "public".into(),
                tables: vec!["orders".into()],
            }])
            .resolve(crate::db::Levels::Flat, None, None);
        let narrowed = shown.narrow_catalog(schemas());
        assert_eq!(narrowed.hidden_in("public"), 1, "accounts is on record");

        let sql = "SELECT * FROM acc";
        let offered = detached(narrowed, COLUMNS)
            .items(sql, sql.len())
            .0
            .into_iter()
            .map(|(_, candidate)| candidate.label)
            .collect::<Vec<_>>();
        assert!(
            !offered.iter().any(|label| label == "accounts"),
            "{offered:?}"
        );
    }

    #[test]
    fn a_block_comment_suppresses_until_it_closes() {
        assert!(labels("/* acc| */ SELECT 1").is_empty());
        assert!(!labels("/* a note */ SELECT * FROM acc|").is_empty());
    }

    #[test]
    fn the_edit_replaces_exactly_the_word_being_typed() {
        let sql = "SELECT * FROM acc";
        let (word, _) = catalog()
            .items(sql, sql.len())
            .0
            .into_iter()
            .next()
            .expect("a relation was offered");
        assert_eq!(&sql[word], "acc");
    }

    #[test]
    fn a_qualified_edit_replaces_the_word_and_not_the_qualifier() {
        let sql = "SELECT o.tot FROM orders o";
        let offset = sql.find(" FROM").expect("the caret sits after `tot`");
        let (word, candidate) = catalog()
            .items(sql, offset)
            .0
            .into_iter()
            .next()
            .expect("a column was offered");
        assert_eq!(&sql[word], "tot");
        assert_eq!(candidate.label, "total");
    }

    /// The first label offered for a caret at `|`, and what accepting it writes.
    fn first_edit(sql: &str, qualify: bool) -> (String, String) {
        let offset = sql.find('|').expect("the test must mark the caret");
        let sql = sql.replace('|', "");
        let completions = SchemaCompletions {
            qualify,
            ..catalog()
        };
        let (_, candidate) = completions
            .items(&sql, offset)
            .0
            .into_iter()
            .next()
            .expect("something was offered");
        (
            candidate.label.clone(),
            candidate.written(completions.engine),
        )
    }

    #[test]
    fn qualifying_writes_a_relation_with_its_schema_and_ranks_it_by_its_name() {
        assert_eq!(
            first_edit("SELECT * FROM eve|", true),
            ("events".to_string(), "audit.events".to_string())
        );
    }

    #[test]
    fn qualifying_does_not_repeat_a_schema_already_typed() {
        assert_eq!(
            first_edit("SELECT * FROM audit.eve|", true),
            ("events".to_string(), "events".to_string())
        );
    }

    #[test]
    fn qualifying_does_not_repeat_a_quoted_schema_already_typed() {
        assert_eq!(
            first_edit("SELECT * FROM \"audit\".eve|", true),
            ("events".to_string(), "events".to_string())
        );
    }

    #[test]
    fn a_qualified_name_quotes_each_part_that_would_not_read_back_unquoted() {
        let completions = SchemaCompletions {
            qualify: true,
            ..detached(
                Catalog {
                    schemas: vec![Schema {
                        name: "Audit Log".to_string(),
                        relations: vec![relation("events")],
                        routines: Vec::new(),
                        sequences: Vec::new(),
                    }],
                    database: None,
                    ..Default::default()
                },
                &[],
            )
        };
        let (_, candidate) = completions
            .items("SELECT * FROM eve", 17)
            .0
            .into_iter()
            .next()
            .expect("a relation was offered");
        assert_eq!(
            candidate.written(completions.engine),
            "\"Audit Log\".events"
        );
    }

    #[test]
    fn a_relation_is_written_bare_unless_qualifying_is_on() {
        assert_eq!(
            first_edit("SELECT * FROM eve|", false),
            ("events".to_string(), "events".to_string())
        );
    }

    #[test]
    fn a_routine_is_offered() {
        assert!(labels("SELECT recalc|").contains(&"recalculate_totals".to_string()));
    }

    #[test]
    fn a_dialects_own_built_ins_are_offered_on_its_engine_only() {
        assert!(labels("SELECT date_tr|").contains(&"date_trunc".to_string()));
        assert!(
            !labels_on(Engine::SqlServer, "SELECT date_tr|").contains(&"date_trunc".to_string())
        );
        assert!(labels_on(Engine::SqlServer, "SELECT getd|").contains(&"GETDATE".to_string()));
        assert!(!labels("SELECT getd|").contains(&"GETDATE".to_string()));
    }

    #[test]
    fn a_built_in_is_written_as_a_call_or_a_bare_value() {
        let written = |sql: &str, label: &str| {
            let completions = catalog();
            let (_, candidate) = completions
                .items(sql, sql.len())
                .0
                .into_iter()
                .find(|(_, candidate)| candidate.label == label)
                .expect("the built-in was offered");
            assert!(candidate.documentation().is_some(), "{label}");
            candidate.written(completions.engine)
        };
        assert_eq!(written("SELECT date_trunc", "date_trunc"), "date_trunc(");
        assert_eq!(written("SELECT now", "now"), "now()");
        assert_eq!(written("SELECT current_d", "CURRENT_DATE"), "CURRENT_DATE");
    }

    #[test]
    fn current_offers_the_current_values() {
        let offered = labels("SELECT CURRENT_|");
        for value in ["CURRENT_DATE", "CURRENT_TIMESTAMP", "CURRENT_USER"] {
            assert!(offered.contains(&value.to_string()), "{offered:?}");
        }
    }

    #[test]
    fn a_keyword_that_is_also_a_built_in_is_offered_once() {
        let offered = labels("SELECT * FROM accounts WHERE email = NUL|");
        assert_eq!(
            offered.iter().filter(|label| *label == "NULL").count(),
            1,
            "{offered:?}"
        );
        let sql = "SELECT * FROM accounts WHERE email = NUL";
        let (_, null) = catalog()
            .items(sql, sql.len())
            .0
            .into_iter()
            .find(|(_, candidate)| candidate.label == "NULL")
            .expect("NULL was offered");
        assert_eq!(null.kind, CompletionItemKind::CONSTANT);
    }

    #[test]
    fn no_built_in_is_offered_where_a_relation_belongs_or_inside_a_literal() {
        assert!(!labels("SELECT * FROM date_tr|").contains(&"date_trunc".to_string()));
        assert!(
            !labels(r#"SELECT "o".date_tr| FROM orders o"#).contains(&"date_trunc".to_string())
        );
        assert!(labels("SELECT 'now|'").is_empty());
    }

    #[test]
    fn a_raw_filter_offers_built_ins() {
        let offered = filter_items(Engine::Postgres, "accounts", "created_at < no|");
        assert!(
            offered.contains(&("no".to_string(), "now".to_string())),
            "{offered:?}"
        );
    }

    #[test]
    fn the_list_is_capped() {
        let wide = (0..500)
            .map(|index| format!("column_{index}"))
            .collect::<Vec<_>>();
        let names = wide.iter().map(String::as_str).collect::<Vec<_>>();
        let completions = detached(
            Catalog {
                schemas: vec![Schema {
                    name: "public".to_string(),
                    relations: vec![relation("wide")],
                    routines: Vec::new(),
                    sequences: Vec::new(),
                }],
                database: None,
                ..Default::default()
            },
            &[("public", "wide", &names)],
        );
        let sql = "SELECT wide. FROM wide";
        let offset = sql.find(' ').unwrap() + "wide.".len() + 1;
        assert_eq!(completions.items(sql, offset).0.len(), MAX_ITEMS);
    }

    #[test]
    fn a_relation_whose_columns_are_not_held_yet_is_asked_for_once() {
        let completions = detached(schemas(), &[]);
        let sql = "SELECT accounts.";

        let (items, wanted) = completions.items(sql, sql.len());
        assert!(items.is_empty(), "nothing is known about its columns yet");
        assert_eq!(wanted, vec![("public".to_string(), "accounts".to_string())]);

        // What the provider does on a miss, so the second keystroke asks for
        // nothing while the first fetch is still out.
        completions.columns.borrow_mut().insert(
            ("public".to_string(), "accounts".to_string()),
            ColumnState::Loading(0),
        );
        assert!(completions.items(sql, sql.len()).1.is_empty());
    }

    #[test]
    fn a_keystroke_asks_for_no_more_relations_than_may_be_in_flight() {
        let many = Catalog {
            schemas: (0..200)
                .map(|n| Schema {
                    name: format!("tenant_{n}"),
                    relations: vec![relation("users")],
                    routines: Vec::new(),
                    sequences: Vec::new(),
                })
                .collect(),
            database: None,
            ..Default::default()
        };
        let completions = detached(many, &[]);
        let sql = "SELECT * FROM users WHERE u";

        let (_, wanted) = completions.items(sql, sql.len());
        assert_eq!(wanted.len(), 200, "every schema's users is wanted");
        let first = completions.admitted(wanted.clone());
        assert_eq!(first, wanted[..FETCHES_IN_FLIGHT]);

        completions
            .columns
            .borrow_mut()
            .insert(first[0].clone(), ColumnState::Loading(0));
        assert_eq!(
            completions.admitted(wanted.clone()).len(),
            FETCHES_IN_FLIGHT - 1
        );
        for key in &first {
            completions
                .columns
                .borrow_mut()
                .insert(key.clone(), ColumnState::Loading(0));
        }
        assert!(completions.admitted(wanted).is_empty());
    }

    #[test]
    fn a_name_the_catalog_does_not_list_is_never_asked_for() {
        // Or a typo would put a describe on the wire for every keystroke it
        // stays on screen.
        let completions = detached(schemas(), &[]);
        let sql = "SELECT accunts.";
        assert!(completions.items(sql, sql.len()).1.is_empty());
    }

    #[test]
    fn a_relation_the_server_would_not_describe_is_not_asked_again() {
        let completions = detached(schemas(), &[]);
        completions.columns.borrow_mut().insert(
            ("public".to_string(), "accounts".to_string()),
            ColumnState::Failed(FETCH_ATTEMPTS),
        );
        let sql = "SELECT accounts.";
        assert!(completions.items(sql, sql.len()).1.is_empty());
    }

    #[test]
    fn a_failure_is_retried_until_the_budget_runs_out() {
        // One blip -- or one statement timeout, which bounds dbdelve's own
        // catalog queries too -- must not silently kill completion for a
        // relation for the rest of the connection.
        let completions = detached(schemas(), &[]);
        let key = ("public".to_string(), "accounts".to_string());
        let sql = "SELECT accounts.";

        for attempts in 0..FETCH_ATTEMPTS {
            completions
                .columns
                .borrow_mut()
                .insert(key.clone(), ColumnState::Failed(attempts));
            assert_eq!(
                completions.items(sql, sql.len()).1,
                vec![key.clone()],
                "a relation that has failed {attempts} times is still worth asking about"
            );
        }
    }

    #[test]
    fn only_the_relations_a_statement_names_are_asked_for() {
        // The whole point of the cache: writing about one table must not fetch
        // the columns of every table in the database.
        let completions = detached(schemas(), &[]);
        let sql = "SELECT e FROM audit.events";
        let (_, wanted) = completions.items(sql, sql.find(" FROM").unwrap());
        assert_eq!(wanted, vec![("audit".to_string(), "events".to_string())]);
    }

    /// The labels offered in a MongoDB buffer for a caret at `|`, over a
    /// catalog holding `users` (sampled: `_id`, `name`, `email`) and `orders`.
    fn mongo_labels(text: &str) -> Vec<String> {
        let offset = text.find('|').expect("the test must mark the caret");
        let text = text.replace('|', "");
        let mut completions = detached(
            Catalog {
                schemas: vec![Schema {
                    name: "shop".to_string(),
                    relations: vec![relation("users"), relation("orders")],
                    routines: Vec::new(),
                    sequences: Vec::new(),
                }],
                database: None,
                ..Default::default()
            },
            &[("shop", "users", &["_id", "name", "email"])],
        );
        completions.engine = Engine::MongoDb;
        completions
            .items(&text, offset)
            .0
            .into_iter()
            .map(|(_, candidate)| candidate.label)
            .collect()
    }

    #[test]
    fn after_db_a_mongo_buffer_offers_collections_then_database_methods() {
        let offered = mongo_labels("db.|");
        assert_eq!(&offered[..2], ["users", "orders"]);
        assert!(offered.contains(&"runCommand".to_string()), "{offered:?}");
        assert_eq!(mongo_labels("db.ord|"), vec!["orders"]);
    }

    #[test]
    fn after_a_collection_its_methods_are_offered() {
        for text in [
            "db.users.|",
            "db.getCollection(\"users\").|",
            "db.getSiblingDB('other').users.|",
        ] {
            let offered = mongo_labels(text);
            assert!(
                offered.contains(&"insertOne".to_string()),
                "{text}: {offered:?}"
            );
            assert!(
                !offered.contains(&"limit".to_string()),
                "{text}: {offered:?}"
            );
        }
        assert_eq!(mongo_labels("db.users.countD|"), vec!["countDocuments"]);
    }

    #[test]
    fn after_find_the_cursor_methods_are_offered() {
        for text in [
            "db.users.find({ a: \")\" }).|",
            "db.users.find({}).sort({ name: 1 })\n  .|",
            "db.users.aggregate([]).|",
        ] {
            let offered = mongo_labels(text);
            assert!(
                offered.contains(&"limit".to_string()),
                "{text}: {offered:?}"
            );
            assert!(
                !offered.contains(&"insertOne".to_string()),
                "{text}: {offered:?}"
            );
        }
        // A cursor method is not offered after a method that returns none.
        assert!(mongo_labels("db.users.countDocuments({}).|").is_empty());
    }

    #[test]
    fn inside_a_document_fields_come_before_operators() {
        let offered = mongo_labels("db.users.find({ na|");
        assert_eq!(offered.first().map(String::as_str), Some("name"));
        assert!(mongo_labels("db.users.find({ age: { $g| } })").contains(&"$gte".to_string()));
        assert!(
            mongo_labels("db.getCollection('users').aggregate([{ $match: { em| } }])")
                .contains(&"email".to_string())
        );
        // No collection named, still operators.
        assert!(mongo_labels("db.runCommand({ $or| })").contains(&"$or".to_string()));
    }

    fn redis_labels(text: &str) -> Vec<String> {
        let offset = text.find('|').expect("the test must mark the caret");
        let text = text.replace('|', "");
        let mut completions = detached(
            Catalog {
                schemas: Vec::new(),
                database: None,
                ..Default::default()
            },
            &[],
        );
        completions.engine = Engine::Redis;
        completions
            .items(&text, offset)
            .0
            .into_iter()
            .map(|(_, candidate)| candidate.label)
            .collect()
    }

    #[test]
    fn a_redis_buffer_offers_command_names_in_a_lines_first_word_only() {
        assert!(redis_labels("hge|").contains(&"HGETALL".to_string()));
        assert!(redis_labels("GET a\n  ft.cre|").contains(&"FT.CREATE".to_string()));
        assert!(redis_labels("GET ke|").is_empty());
        assert!(redis_labels("# ge|").is_empty());
        assert!(redis_labels("|").is_empty());
    }

    #[test]
    fn a_mongo_string_comment_or_regex_offers_nothing() {
        for text in [
            "db.users.find({ name: \"na|\" })",
            "db.users.find({ name: 'it\\'s na|' })",
            "// db.|",
            "db.users.find({ /* na| */ })",
            "db.users.find({ name: /na|/ })",
        ] {
            assert!(mongo_labels(text).is_empty(), "{text}");
        }
        assert!(!mongo_labels("db.users.find({ name: /x/ }).|").is_empty());
        assert!(!mongo_labels("// a note\ndb.|").is_empty());
    }

    /// What a raw filter on relation `name` offers for a caret at `|`: each label,
    /// with the text of the filter's own that accepting it would replace.
    ///
    /// Over a catalog whose relations are named the way a scan of SQL would
    /// misread, each with the same columns.
    fn filter_items(engine: Engine, name: &str, text: &str) -> Vec<(String, String)> {
        const AWKWARD: &[&str] = &["people's", "a--b", "has space", "say \"hi\"", "accounts"];
        let offset = text.find('|').expect("the test must mark the caret");
        let text = text.replace('|', "");
        let held = AWKWARD
            .iter()
            .map(|awkward| ("public", *awkward, &["id", "email"][..]))
            .collect::<Vec<_>>();
        let mut schema = detached(
            Catalog {
                schemas: vec![Schema {
                    name: "public".to_string(),
                    relations: AWKWARD.iter().map(|awkward| relation(awkward)).collect(),
                    routines: Vec::new(),
                    sequences: Vec::new(),
                }],
                database: None,
                ..Default::default()
            },
            &held,
        );
        schema.engine = engine;
        let scope = ("public".to_string(), name.to_string());
        FilterCompletions::new(engine.syntax(), Rc::new(schema), scope)
            .expect("the engine completes a raw filter")
            .items(&text, offset, CompletionTriggerKind::TRIGGER_CHARACTER)
            .0
            .into_iter()
            .map(|(word, candidate)| (text[word].to_string(), candidate.label))
            .collect()
    }

    #[test]
    fn a_raw_filter_offers_its_relations_columns_over_its_own_text() {
        for engine in [Engine::Postgres, Engine::MySql, Engine::SqlServer] {
            for relation in ["accounts", "people's", "a--b", "has space", "say \"hi\""] {
                let offered = filter_items(engine, relation, "id > 5 AND ema|");
                assert_eq!(
                    offered.first(),
                    Some(&("ema".to_string(), "email".to_string())),
                    "{engine:?} {relation}"
                );
            }
        }
        // At the very start of the text.
        let offered = filter_items(Engine::Postgres, "people's", "ema|");
        assert_eq!(
            offered.first(),
            Some(&("ema".to_string(), "email".to_string()))
        );
    }

    #[test]
    fn a_raw_filter_naming_its_own_relation_offers_and_asks_for_it_once() {
        let catalog = Catalog {
            schemas: vec![
                Schema {
                    name: "public".to_string(),
                    relations: vec![relation("accounts")],
                    routines: Vec::new(),
                    sequences: Vec::new(),
                },
                Schema {
                    name: "audit".to_string(),
                    relations: vec![relation("accounts")],
                    routines: Vec::new(),
                    sequences: Vec::new(),
                },
            ],
            database: None,
            ..Default::default()
        };
        let text = "parent_id IN (SELECT id FROM accounts) AND ema";
        let scope = ("public".to_string(), "accounts".to_string());
        let filter = |held: &[(&str, &str, &[&str])]| {
            FilterCompletions::new(
                Syntax::Sql,
                Rc::new(detached(catalog.clone(), held)),
                scope.clone(),
            )
            .expect("SQL completes a raw filter")
            .items(text, text.len(), CompletionTriggerKind::TRIGGER_CHARACTER)
        };

        let (items, _) = filter(&[
            ("public", "accounts", &["id", "email"]),
            ("audit", "accounts", &["id", "embargo"]),
        ]);
        let labels: Vec<_> = items
            .iter()
            .map(|(_, candidate)| candidate.label.as_str())
            .collect();
        assert_eq!(
            labels.iter().filter(|label| **label == "email").count(),
            1,
            "{labels:?}"
        );
        // Another schema's relation of the same name is still the text's.
        assert!(labels.contains(&"embargo"), "{labels:?}");

        let (_, wanted) = filter(&[]);
        let asked = wanted.iter().filter(|key| **key == scope).count();
        assert_eq!(asked, 1, "{wanted:?}");
    }

    #[test]
    fn a_raw_filter_offers_nothing_inside_a_string() {
        assert!(filter_items(Engine::Postgres, "accounts", "email = 'ema|").is_empty());
    }

    #[test]
    fn a_raw_filter_offers_its_relations_enum_values_over_its_own_text() {
        let accepted = |text: &str| {
            let offset = text.find('|').expect("the test must mark the caret");
            let mut text = text.replace('|', "");
            let scope = ("public".to_string(), "accounts".to_string());
            let filter =
                FilterCompletions::new(Syntax::Sql, Rc::new(with_choices(Engine::Postgres)), scope)
                    .expect("SQL completes a raw filter");
            let (range, candidate) = filter
                .items(&text, offset, CompletionTriggerKind::TRIGGER_CHARACTER)
                .0
                .into_iter()
                .next()?;
            text.replace_range(range, &candidate.written(Engine::Postgres));
            Some(text)
        };
        for (text, wanted) in [
            ("status = |", "status = 'draft'"),
            ("accounts.status <> 'dr|'", "accounts.status <> 'draft'"),
            (
                "status IN ('in progress', |)",
                "status IN ('in progress', 'draft')",
            ),
            (
                "id IN (SELECT account_id FROM orders WHERE status = |)",
                "id IN (SELECT account_id FROM orders WHERE status = 'open')",
            ),
            (
                "id IN (SELECT account_id FROM orders) AND status = '|",
                "id IN (SELECT account_id FROM orders) AND status = 'draft'",
            ),
        ] {
            assert_eq!(accepted(text).as_deref(), Some(wanted), "{text}");
        }
        assert_eq!(accepted("orders.status = |"), None);
        assert_eq!(accepted("status = | NULL"), None);
        assert_eq!(accepted("note = $$old status = | here$$"), None);
    }

    #[test]
    fn a_mongo_raw_filter_offers_the_collections_fields() {
        for collection in ["accounts", "people's", "say \"hi\""] {
            let offered = filter_items(Engine::MongoDb, collection, "{ ema|");
            assert_eq!(
                offered.first(),
                Some(&("ema".to_string(), "email".to_string())),
                "{collection}"
            );
        }
        assert!(filter_items(Engine::MongoDb, "accounts", "{ email: \"ema|\" }").is_empty());
    }

    #[test]
    fn a_redis_raw_filter_completes_nothing() {
        let scope = ("0".to_string(), "keys".to_string());
        assert!(FilterCompletions::new(Syntax::Redis, Rc::new(catalog()), scope).is_none());
    }

    /// What typing up to the `|` in `text` offers on a bar over a column whose
    /// values are `choices`, as the text replaced and the values for it.
    fn typed_values(
        choices: &[&str],
        operator: Operator,
        text: &str,
    ) -> Option<(String, Vec<String>)> {
        let choices: Vec<String> = choices.iter().map(|choice| choice.to_string()).collect();
        let offset = text.find('|').expect("a caret");
        let text = text.replace('|', "");
        let (span, offered) = value_items(&choices, operator, &text, offset, Asked::Typed)?;
        let offered = offered.into_iter().map(String::from).collect();
        Some((text[span].to_string(), offered))
    }

    fn offer(replaced: &str, values: &[&str]) -> Option<(String, Vec<String>)> {
        let values = values.iter().map(|value| value.to_string()).collect();
        Some((replaced.to_string(), values))
    }

    const MOODS: [&str; 7] = ["sad", "ok", "happy", "a, b", " odd", "", "two\nlines"];

    #[test]
    fn a_column_bar_offers_the_values_over_the_whole_box() {
        for operator in [Operator::Equals, Operator::NotEquals] {
            assert_eq!(
                typed_values(&MOODS, operator, "h|a"),
                offer("ha", &["happy"])
            );
            assert_eq!(
                typed_values(&MOODS, operator, "a, |"),
                offer("a,", &["a, b"])
            );
        }
        // The bar trims what it holds, so " odd" would ask for another value,
        // and its one row would hide the second line of "two\nlines".
        for typed in ["od|", "tw|"] {
            let replaced = typed.trim_end_matches('|');
            assert_eq!(
                typed_values(&MOODS, Operator::Equals, typed),
                offer(replaced, &[])
            );
        }
    }

    #[test]
    fn a_list_bar_completes_the_item_under_the_caret_and_skips_the_ones_named() {
        for operator in [Operator::InList, Operator::NotInList] {
            let typed = |text| typed_values(&MOODS, operator, text);
            assert_eq!(typed("sad, h|"), offer("h", &["happy"]));
            assert_eq!(typed("sad,|"), offer("", &["ok", "happy"]));
            assert_eq!(typed("sad, |, ok"), offer("", &["happy"]));
            assert_eq!(typed("s|, ok"), offer("s", &["sad"]));
            // One item of the list cannot hold a comma.
            assert_eq!(typed("sad, b|"), offer("b", &[]));
        }
    }

    #[test]
    fn a_column_bar_opens_nothing_over_what_enter_should_apply() {
        for operator in [Operator::Equals, Operator::InList] {
            assert_eq!(typed_values(&MOODS, operator, "|"), None, "emptied");
            assert_eq!(typed_values(&MOODS, operator, "sad|"), None, "a value");
        }
        for operator in [
            Operator::Contains,
            Operator::NotContains,
            Operator::StartsWith,
            Operator::EndsWith,
        ] {
            assert_eq!(typed_values(&MOODS, operator, "pp|"), None, "a fragment");
        }
        let choices = MOODS.map(String::from);
        let picked = |operator: Operator| offers_on_pick(&choices, operator);
        assert!(picked(Operator::Equals) && picked(Operator::NotInList));
        assert!(!picked(Operator::Contains) && !picked(Operator::IsNull));
        assert!(!offers_on_pick(&[], Operator::Equals), "no enum");
        let fragment = value_items(&choices, Operator::Contains, "pp", 2, Asked::Invoked);
        assert_eq!(fragment, Some((0..2, vec!["happy"])));
        let asked = |text: &str| value_items(&choices, Operator::Equals, text, 0, Asked::Invoked);
        assert_eq!(asked(""), Some((0..0, vec!["sad", "ok", "happy", "a, b"])));
        assert_eq!(asked("sad"), Some((0..3, vec!["sad"])));
        let deleted =
            |text: &str| value_items(&choices, Operator::InList, text, text.len(), Asked::Deleted);
        assert_eq!(deleted("sad, "), None, "an item deleted");
        assert_eq!(deleted("sad, o"), Some((5..6, vec!["ok"])));
    }

    #[test]
    fn a_column_bar_reads_fzfs_atoms_as_the_characters_they_are() {
        let choices = ["new", "!new", "new$"];
        let typed = |text| typed_values(&choices, Operator::Equals, text);
        assert_eq!(typed("!n|"), offer("!n", &["!new"]));
        assert_eq!(typed("w$|"), offer("w$", &["new$"]));
        assert_eq!(typed("^n|"), offer("^n", &[]));
    }

    #[test]
    fn a_value_is_marked_only_where_it_starts_with_what_was_typed() {
        assert_eq!(typed_prefix("Happy", "ha"), "Ha");
        for typed in ["", "ap", "happy!"] {
            assert_eq!(typed_prefix("Happy", typed), "");
        }
        assert_eq!(typed_prefix("é", "e"), "");
    }

    #[test]
    fn an_order_a_range_or_a_pattern_offers_no_values() {
        for operator in [Operator::Greater, Operator::Between, Operator::Regex] {
            assert_eq!(typed_values(&MOODS, operator, "s|"), None);
        }
    }

    #[test]
    fn a_second_statement_does_not_borrow_the_first_statements_relations() {
        // Each statement is its own scope: the `accounts` in the first one must
        // not put `email` under the caret in the second.
        let offered = labels("SELECT * FROM accounts;\nSELECT ema| FROM audit.events");
        assert!(
            !offered.contains(&"email".to_string()),
            "a column leaked across a statement boundary: {offered:?}"
        );
    }

    fn key(column: &str, table: &str, referenced: &str) -> ForeignKey {
        ForeignKey {
            column: column.to_string(),
            referenced_schema: "public".to_string(),
            referenced_table: table.to_string(),
            referenced_column: referenced.to_string(),
        }
    }

    fn reference(table: &str, column: &str) -> Reference {
        Reference {
            schema: "public".to_string(),
            table: table.to_string(),
            column: column.to_string(),
            referenced_column: "id".to_string(),
        }
    }

    /// A shop whose every relation has been described, foreign keys and all,
    /// with aliasing on.
    fn shop() -> SchemaCompletions {
        let described: Vec<(&str, Vec<ForeignKey>, Vec<Reference>)> = vec![
            (
                "customers",
                vec![],
                vec![reference("orders", "customer_id")],
            ),
            (
                "orders",
                vec![key("customer_id", "customers", "id")],
                vec![reference("order_items", "order_id")],
            ),
            ("order_items", vec![key("order_id", "orders", "id")], vec![]),
            (
                "employees",
                vec![key("manager_id", "employees", "id")],
                vec![reference("employees", "manager_id")],
            ),
            (
                "posts",
                vec![
                    key("created_by", "users", "id"),
                    key("updated_by", "users", "id"),
                ],
                vec![],
            ),
            ("users", vec![], vec![]),
            (
                "shipments",
                vec![
                    key("order_id", "order_lines", "order_id"),
                    key("line_no", "order_lines", "line_no"),
                ],
                vec![],
            ),
            ("order_lines", vec![], vec![]),
            ("OrderItems", vec![], vec![]),
            ("is_new", vec![], vec![]),
        ];
        let catalog = Catalog {
            schemas: vec![Schema {
                name: "public".to_string(),
                relations: described.iter().map(|(name, ..)| relation(name)).collect(),
                routines: Vec::new(),
                sequences: Vec::new(),
            }],
            database: None,
            ..Default::default()
        };
        let held = described
            .into_iter()
            .map(|(name, foreign_keys, referenced_by)| {
                (
                    ("public".to_string(), name.to_string()),
                    ColumnState::Loaded(Described {
                        columns: vec!["id".to_string()],
                        choices: HashMap::new(),
                        foreign_keys,
                        referenced_by,
                    }),
                )
            })
            .collect();
        SchemaCompletions {
            columns: Rc::new(RefCell::new(held)),
            alias: true,
            ..detached(catalog, &[])
        }
    }

    /// What accepting each suggestion at `|` writes.
    fn offered(completions: &SchemaCompletions, sql: &str) -> Vec<String> {
        let offset = sql.find('|').expect("the test must mark the caret");
        let sql = sql.replace('|', "");
        completions
            .items(&sql, offset)
            .0
            .into_iter()
            .map(|(_, candidate)| candidate.written(completions.engine))
            .collect()
    }

    fn first(sql: &str) -> String {
        offered(&shop(), sql).remove(0)
    }

    #[test]
    fn table_hints_keep_join_keys_while_calls_hide_them() {
        let mut tables = shop();
        tables.engine = Engine::SqlServer;
        for table in [
            "orders (NOLOCK)",
            "orders AS o (UPDLOCK)",
            "[orders] o ( /* read */ TABLOCK )",
        ] {
            let sql = format!("SELECT * FROM {table} JOIN ");
            assert_eq!(tables.joins(&sql, &mut Vec::new()).len(), 2, "{sql}");
        }
        for table in ["orders()", "orders(1)", "orders(lower('x'))"] {
            let sql = format!("SELECT * FROM {table} JOIN ");
            assert!(tables.joins(&sql, &mut Vec::new()).is_empty(), "{sql}");
        }
    }

    #[test]
    fn a_relation_after_from_is_written_with_its_initials() {
        assert_eq!(first("SELECT * FROM custo|"), "customers c");
        assert_eq!(first("SELECT * FROM order_it|"), "order_items oi");
        assert_eq!(first("SELECT * FROM OrderI|"), r#""OrderItems" oi"#);
        assert_eq!(first("SELECT * FROM public.custo|"), "customers c");
    }

    #[test]
    fn completing_catalog_names_preserves_case_and_existing_quotes() {
        let mut catalog = schemas();
        catalog.schemas[1].name = "SalesData".into();
        catalog.schemas[1].relations = vec![relation("OrderItems")];
        let mut completions = detached(
            catalog,
            &[(
                "SalesData",
                "OrderItems",
                &["UnitPrice", "Net\"USD", "quantity"],
            )],
        );
        for (sql, expected) in [
            ("SELECT * FROM OrderI|", r#""OrderItems""#),
            ("SELECT * FROM SalesD|", r#""SalesData""#),
            (r#"SELECT oi.Uni| FROM "OrderItems" oi"#, r#""UnitPrice""#),
            (
                r#"SELECT "OrderItems".| FROM "OrderItems""#,
                r#""UnitPrice""#,
            ),
            (r#"SELECT Net| FROM "OrderItems""#, r#""Net""USD""#),
            (r#"SELECT "Net|" FROM "OrderItems""#, r#"Net""USD"#),
            (r#"SELECT qua| FROM "OrderItems""#, "quantity"),
        ] {
            assert_eq!(offered(&completions, sql)[0], expected, "{sql}");
        }
        completions.qualify = true;
        assert_eq!(
            offered(&completions, "SELECT * FROM OrderI|")[0],
            r#""SalesData"."OrderItems""#
        );
        assert_eq!(
            offered(&completions, r#"SELECT * FROM "SalesData".OrderI|"#)[0],
            r#""OrderItems""#
        );
        assert_eq!(
            offered(&completions, r#"SELECT * FROM "OrderI|""#)[0],
            "OrderItems"
        );
    }

    #[test]
    fn identifier_quotes_follow_the_dialect_and_leave_collections_alone() {
        let mut completions = shop();
        for engine in [Engine::Postgres, Engine::Oracle, Engine::Snowflake] {
            completions.engine = engine;
            assert_eq!(
                offered(&completions, "SELECT * FROM OrderI|")[0],
                r#""OrderItems" oi"#,
                "{engine:?}"
            );
        }
        for engine in [
            Engine::MySql,
            Engine::MariaDb,
            Engine::Sqlite,
            Engine::Turso,
            Engine::DuckDb,
            Engine::SqlServer,
            Engine::ClickHouse,
            Engine::Databricks,
            Engine::Generic,
        ] {
            completions.engine = engine;
            assert_eq!(
                offered(&completions, "SELECT * FROM OrderI|")[0],
                "OrderItems oi",
                "{engine:?}"
            );
        }
        completions.engine = Engine::MongoDb;
        assert_eq!(offered(&completions, "db.OrderI|")[0], "OrderItems");
    }

    #[test]
    fn a_catalog_keyword_stays_quoted_even_when_case_does_not_matter() {
        let mut catalog = schemas();
        catalog.schemas[0].relations = vec![
            relation("Order"),
            relation("OrderItems"),
            relation("Default"),
        ];
        let mut completions = detached(catalog, &[]);
        completions.engine = Engine::Sqlite;
        completions.alias = true;
        completions.columns.borrow_mut().insert(
            ("public".into(), "OrderItems".into()),
            ColumnState::Loaded(Described {
                columns: vec!["Default".into(), "Index".into(), "OrderId".into()],
                foreign_keys: vec![key("OrderId", "Order", "Group")],
                ..Described::default()
            }),
        );
        assert_eq!(
            offered(&completions, "SELECT * FROM Ord|")[0],
            r#""Order" o"#
        );
        assert_eq!(
            offered(&completions, "SELECT * FROM OrderItems oi JOIN Ord|")[0],
            r#""Order" o ON o."Group" = oi.OrderId"#
        );
        assert_eq!(
            offered(&completions, "SELECT * FROM Def|")[0],
            r#""Default" d"#
        );
        for name in ["Default", "Index"] {
            let sql = format!("SELECT oi.{}| FROM OrderItems oi", &name[..3]);
            assert_eq!(offered(&completions, &sql)[0], format!(r#""{name}""#));
        }
    }

    #[test]
    fn existing_delimiters_keep_the_name_inside_and_the_alias_outside() {
        let mut completions = shop();
        completions.engine = Engine::Sqlite;
        completions.columns.borrow_mut().insert(
            ("public".into(), "OrderItems".into()),
            ColumnState::Loaded(Described {
                columns: vec!["Net\"USD".into(), "Line Total".into(), "Tick`Price".into()],
                ..Described::default()
            }),
        );
        for (marked, expected) in [
            ("SELECT * FROM [OrderI|]", "SELECT * FROM [OrderItems]"),
            ("SELECT * FROM [OrderI|", "SELECT * FROM [OrderItems] oi"),
            (
                "SELECT * FROM orders JOIN [cust|]",
                "SELECT * FROM orders JOIN [customers]",
            ),
            (
                r#"SELECT [Net|] FROM OrderItems"#,
                r#"SELECT [Net"USD] FROM OrderItems"#,
            ),
            (
                r#"SELECT `Net|` FROM OrderItems"#,
                r#"SELECT `Net"USD` FROM OrderItems"#,
            ),
            (
                "SELECT `Tick|` FROM OrderItems",
                "SELECT `Tick``Price` FROM OrderItems",
            ),
            (
                "SELECT Line| FROM OrderItems",
                r#"SELECT "Line Total" FROM OrderItems"#,
            ),
        ] {
            let at = marked.find('|').unwrap();
            let mut sql = marked.replace('|', "");
            let (edit, candidate) = completions.items(&sql, at).0.remove(0);
            sql.replace_range(edit, &candidate.written(completions.engine));
            assert_eq!(sql, expected, "{marked}");
        }
        completions.engine = Engine::MySql;
        assert_eq!(
            offered(&completions, "SELECT Line| FROM OrderItems")[0],
            "`Line Total`"
        );
    }

    #[test]
    fn completing_a_word_only_closes_its_own_opening_quote() {
        for (sql, expected) in [
            (r#"SELECT 1 AS "ID "FRO"#, r#"SELECT 1 AS "ID "FROM"#),
            (
                r#"SELECT * FROM "OrderI"#,
                r#"SELECT * FROM "OrderItems" oi"#,
            ),
        ] {
            let (range, candidate) = shop().items(sql, sql.len()).0.remove(0);
            let mut edited = sql.to_owned();
            edited.replace_range(range, &candidate.written(Engine::Postgres));
            assert_eq!(edited, expected);
        }
    }

    #[test]
    fn a_join_quotes_catalog_names_but_keeps_the_statements_alias() {
        let completions = shop();
        completions.columns.borrow_mut().insert(
            ("public".into(), "OrderItems".into()),
            ColumnState::Loaded(Described {
                foreign_keys: vec![key("CustomerId", "customers", "PrimaryKey")],
                ..Described::default()
            }),
        );
        assert_eq!(
            offered(&completions, r#"SELECT * FROM "OrderItems" JOIN cust|"#)[0],
            r#"customers c ON c."PrimaryKey" = "OrderItems"."CustomerId""#
        );
        for sql in [
            r#"SELECT * FROM "OrderItems" OI JOIN cust|"#,
            r#"SELECT * FROM "OrderItems"OI JOIN cust|"#,
        ] {
            assert_eq!(
                offered(&completions, sql)[0],
                r#"customers c ON c."PrimaryKey" = OI."CustomerId""#,
                "{sql}"
            );
        }
        assert_eq!(
            offered(
                &completions,
                r#"SELECT * FROM "OrderItems" AS "OI" JOIN cust|"#
            )[0],
            r#"customers c ON c."PrimaryKey" = "OI"."CustomerId""#
        );
    }

    #[test]
    fn an_alias_steps_around_the_statements_own_and_around_keywords() {
        assert_eq!(
            first("SELECT * FROM order_items oi JOIN OrderI|"),
            r#""OrderItems" oi2"#
        );
        assert_eq!(
            first("SELECT * FROM users o JOIN order_lin|"),
            "order_lines ol"
        );
        assert_eq!(first("SELECT * FROM users c JOIN custo|"), "customers c2");
        // `in` would not read back as a name.
        assert_eq!(first("SELECT * FROM is_n|"), "is_new in2");
        // The word being typed is not a relation the statement holds.
        assert_eq!(first("SELECT * FROM c|"), "customers c");
    }

    #[test]
    fn no_alias_is_written_where_none_belongs() {
        assert_eq!(
            first(r#"SELECT "OrderItems"."UnitPrice" FROM OrderI|"#),
            r#""OrderItems""#
        );
        for sql in [
            "UPDATE custo|",
            "INSERT INTO custo|",
            "DELETE FROM custo|",
            "SELECT * FROM custo| c",
            "SELECT * FROM custo| AS c",
            "SELECT * FROM custo|mers",
        ] {
            assert_eq!(first(sql), "customers", "{sql}");
        }
        assert_eq!(first("SELECT * FROM custo| WHERE true"), "customers c");
        assert_eq!(
            first("SELECT * FROM (SELECT * FROM custo|) x"),
            "customers c"
        );

        let off = SchemaCompletions {
            alias: false,
            ..shop()
        };
        assert_eq!(
            offered(&off, "SELECT * FROM orders o JOIN custo|")[0],
            "customers"
        );
    }

    #[test]
    fn a_join_is_offered_with_the_condition_a_foreign_key_implies() {
        // The key is the joined relation's own, found from who points back.
        assert_eq!(
            offered(&shop(), "SELECT * FROM orders o JOIN order_it|")[..2],
            ["order_items oi ON oi.order_id = o.id", "order_items oi"]
        );
        // The key is the held relation's.
        assert_eq!(
            first("SELECT * FROM orders o JOIN cust|"),
            "customers c ON c.id = o.customer_id"
        );
        // A relation with no alias is named in full.
        assert_eq!(
            first("SELECT * FROM public.orders LEFT JOIN cust|"),
            "customers c ON c.id = orders.customer_id"
        );
        assert_eq!(
            first("SELECT * FROM orders o JOIN public.cust|"),
            "customers c ON c.id = o.customer_id"
        );
    }

    #[test]
    fn many_join_targets_keep_exact_names_and_skip_ambiguous_references() {
        let mut completions = shop();
        let catalog = Arc::make_mut(&mut completions.catalog);
        let mut other = catalog.schemas[0].clone();
        other.name = "other".into();
        other.relations = vec![relation("users")];
        catalog.schemas.push(other);
        let mut references = vec![reference("customers", "customer_id"); 40];
        references.push(Reference {
            schema: String::new(),
            ..reference("users", "user_id")
        });
        references.push(reference("Users", "user_id"));
        completions.columns.borrow_mut().insert(
            ("public".into(), "orders".into()),
            ColumnState::Loaded(Described {
                referenced_by: references,
                ..Default::default()
            }),
        );
        let joins = completions.joins("SELECT * FROM orders o JOIN ", &mut Vec::new());
        assert_eq!(joins.len(), 1);
        assert_eq!(joins[0].target.label, "customers");
        assert_eq!(joins[0].onto, "o");
    }

    #[test]
    fn a_join_outside_the_best_fifty_names_still_leads() {
        let mut completions = shop();
        let schema = &mut Arc::make_mut(&mut completions.catalog).schemas[0];
        schema
            .relations
            .splice(0..0, (0..MAX_ITEMS).map(|i| relation(&format!("o{i}"))));
        let rows = offered(&completions, "SELECT * FROM order_items oi JOIN o|");
        assert_eq!(rows.len(), MAX_ITEMS);
        assert_eq!(rows[0], "orders o ON o.id = oi.order_id");
    }

    #[test]
    fn sql_fast_path_only_skips_positions_with_no_completions() {
        let catalog = catalog();
        for sql in [
            "SELECT * FROM public.",
            "SELECT a.id FROM accounts a",
            "SELECT 'ǽ';\n-- name",
            "SELECT $a_1, (x)",
        ] {
            let text = Rope::from(sql);
            for at in 0..=text.len() {
                if !sql_completion_possible(&text, at) {
                    let (items, wanted) = catalog.items(sql, at);
                    assert!(items.is_empty() && wanted.is_empty(), "{sql:?} at {at}");
                }
            }
        }
    }

    #[test]
    fn sql_fast_path_skips_no_place_an_enum_value_is_offered() {
        let completions = with_choices(Engine::Postgres);
        for sql in [
            "SELECT * FROM accounts WHERE status =\n  'in progress' AND id = 1",
            "SELECT * FROM accounts WHERE status <> 'draft', id",
            "SELECT * FROM accounts WHERE status IN ('draft', 'in progress' )",
            "SELECT * FROM accounts WHERE größe = 'x, y' ",
            "UPDATE accounts SET status = ",
        ] {
            let text = Rope::from(sql);
            let mut offered = 0;
            for at in 0..=sql.len() {
                let (items, wanted) =
                    completions.items_in(sql, at, None, CompletionTriggerKind::INVOKED);
                let some = !items.is_empty() || !wanted.is_empty();
                offered += usize::from(some);
                assert!(
                    !some || sql_completion_possible(&text, at),
                    "{sql:?} at {at}"
                );
            }
            assert!(offered > 0, "{sql:?}");
        }
        for sql in ["SELECT id ", "SELECT id\nFROM accounts ", "SELECT 'a'\n + "] {
            assert!(
                !sql_completion_possible(&Rope::from(sql), sql.len()),
                "{sql:?}"
            );
        }
    }

    #[test]
    fn shortlisting_preserves_the_full_stable_ranking() {
        let names: Vec<_> = (0..300)
            .map(|n| format!("audit_{n:03}"))
            .chain(["audit", "áudit", "au"].map(String::from))
            .collect();
        let mut fuzzy = Fuzzy::new();
        for prefix in ["", "a", "au", "dt1", "zz"] {
            let catalog = || {
                names.iter().map(|label| CatalogName {
                    label,
                    schema: "public",
                    kind: CompletionItemKind::FIELD,
                })
            };
            let full = rank(
                catalog().map(|name| name.candidate(false)).collect(),
                &Query::new(prefix),
                &mut fuzzy,
            );
            let limited = catalog_matches(catalog(), false, &Query::new(prefix), &mut fuzzy);
            assert!(
                limited
                    .iter()
                    .map(|item| &item.label)
                    .eq(full.iter().map(|item| &item.label))
            );
        }
    }

    #[test]
    fn a_join_leads_a_relation_that_matches_better() {
        assert_eq!(
            offered(&shop(), "SELECT * FROM order_items oi JOIN o|")[0],
            "orders o ON o.id = oi.order_id"
        );
    }

    #[test]
    fn keys_onto_one_relation_are_told_apart_from_one_key_of_many_columns() {
        assert_eq!(
            offered(&shop(), "SELECT * FROM posts p JOIN us|")[..3],
            [
                "users u ON u.id = p.created_by",
                "users u ON u.id = p.updated_by",
                "users u"
            ]
        );
        assert_eq!(
            first("SELECT * FROM shipments s JOIN order_l|"),
            "order_lines ol ON ol.order_id = s.order_id AND ol.line_no = s.line_no"
        );
    }

    #[test]
    fn a_relation_already_held_is_joined_again_only_to_itself() {
        assert_eq!(
            offered(&shop(), "SELECT * FROM employees e JOIN emp|"),
            [
                "employees e2 ON e2.id = e.manager_id",
                "employees e2 ON e2.manager_id = e.id",
                "employees e2"
            ]
        );
        assert_eq!(
            offered(
                &shop(),
                "SELECT * FROM orders o JOIN order_items oi ON oi.order_id = o.id JOIN ord|"
            )[0],
            "orders o2"
        );
    }

    #[test]
    fn no_condition_is_written_in_front_of_the_statements_own() {
        assert_eq!(
            first("SELECT * FROM orders o JOIN cust| ON true"),
            "customers c"
        );
        assert_eq!(first("SELECT * FROM orders o, cust|"), "customers");
    }

    #[test]
    fn no_condition_follows_a_join_that_takes_none_or_names_a_relation_out_of_reach() {
        for sql in [
            "SELECT * FROM orders o CROSS JOIN cust|",
            "SELECT * FROM orders o NATURAL LEFT JOIN cust|",
            "SELECT * FROM orders o JOIN cust| /* keep */ ON true",
            "WITH x AS (SELECT * FROM orders o) SELECT * FROM users u JOIN cust|",
        ] {
            assert!(!first(sql).contains(" ON "), "{sql}");
        }
        assert_eq!(
            first("SELECT * FROM users u JOIN (SELECT * FROM orders o JOIN cust|"),
            "customers c ON c.id = o.customer_id"
        );
    }

    #[test]
    fn a_condition_names_only_what_the_query_at_the_caret_can_see() {
        for sql in [
            "SELECT 'FROM orders o' AS note FROM users u JOIN cust|",
            "SELECT 1 /* FROM orders o */ FROM users u JOIN cust|",
            "WITH orders AS (SELECT id FROM users) SELECT * FROM orders o JOIN cust|",
            "WITH orders AS MATERIALIZED (SELECT 1) SELECT * FROM orders o JOIN cust|",
            "SELECT o.id FROM orders o UNION ALL SELECT u.id FROM users u JOIN cust|",
        ] {
            assert_eq!(first(sql), "customers c", "{sql}");
        }
        assert_eq!(
            first("SELECT * FROM orders /* the shop's */ o JOIN cust|"),
            "customers c ON c.id = o.customer_id"
        );
    }

    #[test]
    fn a_relation_the_statement_reaches_into_by_name_keeps_its_name() {
        assert_eq!(first("SELECT customers.id FROM custo|"), "customers");
        assert_eq!(
            first("SELECT customers.id FROM orders o JOIN custo|"),
            "customers ON customers.id = o.customer_id"
        );
        assert_eq!(first("SELECT o.id FROM custo|"), "customers c");
        // One in a subquery is not beside it.
        assert_eq!(
            first("SELECT employees.id FROM emp| WHERE EXISTS (SELECT 1 FROM employees e)"),
            "employees"
        );
        assert_eq!(
            first("SELECT employees.id FROM employees JOIN emp|"),
            "employees e ON e.id = employees.manager_id"
        );
    }

    #[test]
    fn a_key_into_a_schema_the_catalog_does_not_hold_joins_nothing() {
        let completions = shop();
        let listed = |schema: &str, name: &str| {
            completions
                .listed(schema, name, None)
                .map(|target| (target.schema.to_string(), target.label.to_string()))
        };
        assert_eq!(
            listed("public", "users"),
            Some(("public".to_string(), "users".to_string()))
        );
        assert_eq!(listed("elsewhere", "users"), None);
        assert_eq!(
            listed("", "users"),
            Some(("public".to_string(), "users".to_string()))
        );
    }

    #[test]
    fn two_keys_of_two_columns_onto_one_relation_stay_whole() {
        let keys = [
            key("billing_tenant", "addresses", "tenant_id"),
            key("billing_id", "addresses", "id"),
            key("shipping_tenant", "addresses", "tenant_id"),
            key("shipping_id", "addresses", "id"),
        ];
        let columns = foreign_keys(&keys)
            .into_iter()
            .map(|(_, columns)| columns.len())
            .collect::<Vec<_>>();
        assert_eq!(columns, [2, 2]);
    }

    #[test]
    fn a_join_asks_for_the_keys_of_a_relation_not_yet_described() {
        let completions = SchemaCompletions {
            columns: ColumnCache::default(),
            ..shop()
        };
        let sql = "SELECT * FROM orders o JOIN cust";
        let (items, wanted) = completions.items(sql, sql.len());
        assert_eq!(wanted, [("public".to_string(), "orders".to_string())]);
        assert_eq!(items[0].1.written(Engine::Postgres), "customers c");
    }

    #[test]
    fn a_filter_bar_writes_no_alias() {
        let scope = ("public".to_string(), "orders".to_string());
        let bar = FilterCompletions::new(Syntax::Sql, Rc::new(shop()), scope).unwrap();
        let text = "id IN (SELECT id FROM cust";
        let (items, _) = bar.items(text, text.len(), CompletionTriggerKind::TRIGGER_CHARACTER);
        assert_eq!(items[0].1.written(Engine::Postgres), "customers");
    }

    /// The schema and relation [`relation_named`] finds for the name at `|`,
    /// with `schema_in` the session's schema.
    fn named(sql: &str, schema_in: Option<&str>) -> Option<(String, String)> {
        let mut catalog = schemas();
        catalog.schemas[0].relations.push(relation("Events"));
        catalog.schemas[1].relations.push(relation("accounts"));
        let offset = sql.find('|').expect("the test must mark the caret");
        let sql = sql.replace('|', "");
        let (_, parts) = sql::name_at(Engine::Postgres, &sql, offset)?;
        let (schema, relation) = relation_named(&catalog, &parts, schema_in)?;
        Some((schema.name.clone(), relation.name.clone()))
    }

    #[test]
    fn a_name_in_a_statement_finds_the_one_relation_it_means() {
        let found = |schema: &str, name: &str| Some((schema.to_string(), name.to_string()));
        assert_eq!(
            named("SELECT * FROM aud|it.events", None),
            found("audit", "events")
        );
        assert_eq!(named("SELECT * FROM AUDIT.ORD|ERS", None), None);
        assert_eq!(
            named("SELECT * FROM ORD|ERS", None),
            found("public", "orders")
        );
        assert_eq!(named("SELECT * FROM \"ORD|ERS\"", None), None);
        // Listed in two schemas: the session's, and otherwise neither.
        assert_eq!(named("SELECT * FROM acc|ounts", None), None);
        assert_eq!(
            named("SELECT * FROM acc|ounts", Some("audit")),
            found("audit", "accounts")
        );
        // `Events` and `events` both match a bare name; the exact spelling wins.
        assert_eq!(
            named("SELECT * FROM even|ts", None),
            found("audit", "events")
        );
        assert_eq!(
            named("SELECT * FROM \"Even|ts\"", None),
            found("public", "Events")
        );
        assert_eq!(named("SELECT * FROM missing.acc|ounts", None), None);
    }

    #[test]
    fn a_relation_link_carries_any_name_back_whole() {
        let uri = relation_uri(3..18, "my schema", "a/b.c\"d").expect("a link is a valid URI");
        assert_eq!(
            relation_of(&uri),
            Some((3, "my schema".to_string(), "a/b.c\"d".to_string()))
        );
        let other = "https://example.com".parse().expect("a valid URI");
        assert_eq!(relation_of(&other), None);
    }
}
