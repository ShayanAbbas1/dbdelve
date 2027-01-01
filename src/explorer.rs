use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ops::Range,
    path::{Path, PathBuf},
};

use gpui_component::tree::{TreeItem, TreeState};

use crate::db::{
    Catalog, Engine, EngineSpec, ForeignTable, MaterializedViewDrop, RelationKind, Routine,
    RoutineKind, Schema, SelectTop, Shown, Syntax, Target, Truncate,
};
use crate::fuzzy::{Fuzzy, Query};
use crate::{mql, redis_cmd};

/// The row counts a preview can be asked for besides none at all, and the one
/// it opens with. The grid shows which one is in effect.
pub const ROW_LIMITS: [usize; 6] = [100, 1_000, 2_000, 10_000, 50_000, 100_000];
pub const PREVIEW_ROW_LIMIT: usize = ROW_LIMITS[1];

/// The most rows a limit may ask for: a relation's preview writes it into its
/// `LIMIT`, and Postgres reads that as a `bigint`.
pub const MAX_ROW_LIMIT: usize = i64::MAX as usize;

pub(crate) const RELATION_CATEGORIES: [(RelationKind, &str); 6] = [
    (RelationKind::Table, "Tables"),
    (RelationKind::PartitionedTable, "Partitioned Tables"),
    (RelationKind::View, "Views"),
    (RelationKind::MaterializedView, "Materialized Views"),
    (RelationKind::ForeignTable, "Foreign Tables"),
    (RelationKind::Dictionary, "Dictionaries"),
];

const ROUTINE_CATEGORIES: [(RoutineKind, &str); 2] = [
    (RoutineKind::Function, "Functions"),
    (RoutineKind::Procedure, "Procedures"),
];

/// The id of the sidebar's Files group, the profile's files and saved
/// queries listed above its schemas. Still `queries`, the id it had as the
/// Queries group, so the fold stored for it in `profiles.toml` still applies.
pub const FILES_GROUP: &str = "queries";

/// What a saved query's row id starts with. Its name follows: query names are
/// file names, so no other row's id can take this shape.
const QUERY_ROW: &str = "query:";

/// What a listed file's row id starts with, its path following.
const FILE_ROW: &str = "file:";

/// Whether a row is a schema's own: the only row "Set as Active Schema" and
/// "Show Diagram" mean anything on. Asked by id, since a schema's label can be anything,
/// "Files" included.
pub fn is_schema_row(id: &str) -> bool {
    id.starts_with(SCHEMA_ROW)
}

/// The schema a schema row (see [`is_schema_row`]) is, as the server listed
/// it: taken from the row's id, which holds the name whole, and not from its
/// label.
pub fn schema_row_name(id: &str) -> Option<&str> {
    id.strip_prefix(SCHEMA_ROW)
}

const SCHEMA_ROW: &str = "schema-";

/// The row id of a schema.
pub fn schema_row(name: &str) -> String {
    format!("{SCHEMA_ROW}{name}")
}

/// The one row an unread schema holds ([`Catalog::unread`]). Its id starts
/// where no other row's does, and names the schema after its length.
fn unread_row(schema: &str) -> String {
    format!("unread:{}:{schema}", schema.len())
}

/// Whether each top-level row of an unfiltered sidebar opens: as `saved`
/// says where it names the row, and otherwise a schema only when it is
/// `within`, the one the connection works in (`Profile::explorer_opens_on`),
/// or, when `within` names none listed, the only schema there is. So a
/// database of many schemas opens on the one being worked in, and one of a
/// single schema is not a lone closed row. Any other row `saved` does not
/// name is left as built.
pub fn root_folds(
    items: &[TreeItem],
    saved: &BTreeMap<String, bool>,
    within: Option<&str>,
) -> HashMap<String, bool> {
    let schemas: Vec<&str> = items
        .iter()
        .filter_map(|item| item.id.strip_prefix(SCHEMA_ROW))
        .collect();
    let lone = schemas.len() == 1 && !schemas.iter().any(|schema| Some(*schema) == within);
    items
        .iter()
        .filter_map(|item| {
            let open = saved.get(item.id.as_ref()).copied().or_else(|| {
                let schema = item.id.strip_prefix(SCHEMA_ROW)?;
                Some(lone || within == Some(schema))
            })?;
            Some((item.id.to_string(), open))
        })
        .collect()
}

/// Borrow roots for a rebuild. Cloning a TreeItem would copy its entire
/// subtree just to read the expansion state of a few folders.
pub(crate) fn roots(state: &TreeState) -> impl Iterator<Item = &TreeItem> {
    (0..)
        .map_while(|ix| state.entry(ix))
        .filter(|entry| entry.is_root())
        .map(|entry| entry.item())
}

/// Whether each folder in `items` is open, by row id, to put back on a
/// rebuild with [`with_folds`].
pub fn folds<'a>(items: impl IntoIterator<Item = &'a TreeItem>) -> HashMap<String, bool> {
    let mut folds = HashMap::new();
    let mut stack: Vec<_> = items.into_iter().filter(|item| item.is_folder()).collect();
    while let Some(item) = stack.pop() {
        folds.insert(item.id.to_string(), item.is_expanded());
        stack.extend(item.children.iter().filter(|child| child.is_folder()));
    }
    folds
}

/// `items` with every folder `folds` names opened or closed as it says. A
/// row it does not name keeps the state it was built with.
pub fn with_folds(items: Vec<TreeItem>, folds: &HashMap<String, bool>) -> Vec<TreeItem> {
    items
        .into_iter()
        .map(|mut item| {
            item.children = with_folds(std::mem::take(&mut item.children), folds);
            match folds.get(item.id.as_ref()) {
                Some(&expanded) => item.expanded(expanded),
                None => item,
            }
        })
        .collect()
}

/// The saved query a row stands for, by its row id.
pub fn saved_query(id: &str) -> Option<&str> {
    id.strip_prefix(QUERY_ROW)
}

/// The row id of a saved query, the inverse of [`saved_query`].
pub fn query_row(name: &str) -> String {
    format!("{QUERY_ROW}{name}")
}

/// The row id of a file the Files group lists. Matched against the listed
/// paths rather than parsed back, since a path need not be UTF-8. Spelled by
/// `Debug`, which escapes the bytes that are not, where `display` would make
/// two such paths one row.
pub fn file_row(path: &Path) -> String {
    format!("{FILE_ROW}{path:?}")
}

pub fn is_file_row(id: &str) -> bool {
    id.starts_with(FILE_ROW)
}

/// The row id of a relation. By name and not by place, so that a row is the
/// same row after a schema refresh has moved the catalog around it.
pub fn relation_row(schema: &str, relation: &str) -> String {
    format!("relation-{schema}\0{relation}")
}

fn routine_row(schema: &str, routine: &Routine) -> String {
    routine_id(routine.kind, schema, &crate::session::routine_name(routine))
}

/// The row id of a sequence, by name like a relation's.
pub fn sequence_row(schema: &str, name: &str) -> String {
    format!("sequence-{schema}\0{name}")
}

/// `name` is a routine's name and arguments, as its tab is named.
fn routine_id(kind: RoutineKind, schema: &str, name: &str) -> String {
    format!("routine-{kind:?}-{schema}\0{name}")
}

/// The row id of the object a tab shows. A routine is found by its name and
/// arguments, as its tab is named: the name alone does not tell overloads
/// apart, and a relation of the same name is another object entirely.
pub fn object_row(catalog: &Catalog, schema: &str, name: &str, kind: ObjectKind) -> Option<String> {
    let schema = catalog
        .schemas
        .iter()
        .find(|candidate| candidate.name == schema)?;
    match kind {
        ObjectKind::Relation(_) => schema
            .relations
            .iter()
            .find(|relation| relation.name == name)
            .map(|relation| relation_row(&schema.name, &relation.name)),
        ObjectKind::Routine(kind) => schema
            .routines
            .iter()
            .find(|routine| {
                routine.kind == kind && crate::session::matches_routine_name(routine, name)
            })
            .map(|routine| routine_row(&schema.name, routine)),
        ObjectKind::Sequence => schema
            .sequences
            .iter()
            .find(|sequence| *sequence == name)
            .map(|sequence| sequence_row(&schema.name, sequence)),
    }
}

/// Whether the row `id` is the row `front`, or a folder's or a pin's
/// shortcut to it.
pub fn stands_for(id: &str, front: &str, shortcuts: &HashMap<String, Shortcut>) -> bool {
    id == front
        || shortcuts
            .get(id)
            .and_then(Shortcut::repeats)
            .is_some_and(|row| row == front)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExplorerTarget {
    Relation {
        schema_index: usize,
        relation_index: usize,
    },
    Routine {
        schema_index: usize,
        routine_index: usize,
    },
    /// Listed and nothing more: a sequence opens no tab (D-24).
    Sequence {
        schema_index: usize,
        sequence_index: usize,
    },
}

/// What kind of object a row stands for. The sidebar draws an icon from this;
/// the kind lives here rather than an `IconName` so the tree stays comparable
/// in tests and free of the widget library's types.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ObjectKind {
    Relation(RelationKind),
    Routine(RoutineKind),
    /// Its own kind and never a [`RelationKind`], so no path that reads,
    /// edits, drops or imports into a relation can be reached with one.
    Sequence,
}

/// What the sidebar knows about one openable row: where it points, and what it
/// is. One map rather than two, so a leaf can never end up with a target and no
/// kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExplorerLeaf {
    pub target: ExplorerTarget,
    pub kind: ObjectKind,
    pub size: Option<u64>,
}

impl ObjectKind {
    /// How a shortcut stores the kind: by name, so a kind this build lacks
    /// costs that one shortcut rather than the profile it is in.
    pub fn slug(self) -> &'static str {
        match self {
            ObjectKind::Relation(RelationKind::Table) => "table",
            ObjectKind::Relation(RelationKind::PartitionedTable) => "partitioned_table",
            ObjectKind::Relation(RelationKind::View) => "view",
            ObjectKind::Relation(RelationKind::MaterializedView) => "materialized_view",
            ObjectKind::Relation(RelationKind::ForeignTable) => "foreign_table",
            ObjectKind::Relation(RelationKind::Dictionary) => "dictionary",
            ObjectKind::Routine(RoutineKind::Function) => "function",
            ObjectKind::Routine(RoutineKind::Procedure) => "procedure",
            ObjectKind::Sequence => "sequence",
        }
    }

    pub fn from_slug(slug: &str) -> Option<Self> {
        RELATION_CATEGORIES
            .map(|(kind, _)| ObjectKind::Relation(kind))
            .into_iter()
            .chain(ROUTINE_CATEGORIES.map(|(kind, _)| ObjectKind::Routine(kind)))
            .chain([ObjectKind::Sequence])
            .find(|kind| kind.slug() == slug)
    }
}

#[derive(Default)]
pub struct ExplorerTree {
    pub items: Vec<TreeItem>,
    pub leaves: HashMap<String, ExplorerLeaf>,
    /// The characters of each row's own name the filter matched, by row id.
    /// A row kept only because its schema or parent matched has none.
    pub highlights: HashMap<String, Vec<Range<usize>>>,
    /// What each row in a folder or the Pinned group stands for, by row id.
    pub shortcuts: HashMap<String, Shortcut>,
    /// What the include filter dropped from the catalog this tree was built
    /// from, so a count can say how many of how many it shows.
    pub left_out: usize,
    /// How many relations a schema's table list hid from each schema row
    /// drawn, by row id: only the schemas it hid some of. A count draws
    /// `N of M` for these, M being N's relations plus these.
    pub tables_left_out: HashMap<String, usize>,
    /// What each category row's objects add up to on disk, by row id: the
    /// rows the filter kept, of those whose size is known. A category with
    /// none known has no entry.
    pub category_sizes: HashMap<String, u64>,
}

impl ExplorerTree {
    /// `other`'s rows after this one's.
    pub fn extend(&mut self, other: ExplorerTree) {
        self.items.extend(other.items);
        self.leaves.extend(other.leaves);
        self.highlights.extend(other.highlights);
        self.shortcuts.extend(other.shortcuts);
        self.left_out += other.left_out;
        self.tables_left_out.extend(other.tables_left_out);
        self.category_sizes.extend(other.category_sizes);
    }
}

/// One filter pass over the catalog: the query parsed once, and what the rows
/// it keeps record as they are built.
pub(crate) struct Builder {
    query: Query,
    fuzzy: Option<Fuzzy>,
    lowercase: String,
    leaves: HashMap<String, ExplorerLeaf>,
    highlights: HashMap<String, Vec<Range<usize>>>,
}

impl Builder {
    pub(crate) fn new(filter: &str) -> Self {
        Self {
            query: Query::new(filter),
            // A matcher owns a large scratch buffer. Empty searches and
            // trees without candidates never need it.
            fuzzy: None,
            lowercase: filter.trim().to_lowercase(),
            leaves: HashMap::new(),
            highlights: HashMap::new(),
        }
    }

    pub(crate) fn matches(&mut self, name: &str) -> bool {
        self.query.is_empty()
            || self
                .fuzzy
                .get_or_insert_with(Fuzzy::new)
                .matches(&self.query, name)
    }

    /// Whether the row `id`'s own name matches, noting which characters did.
    pub(crate) fn name_matches(&mut self, id: &str, name: &str) -> bool {
        if !self.matches(name) {
            return false;
        }
        self.mark(id, name);
        true
    }

    fn mark(&mut self, id: &str, name: &str) {
        let Some(fuzzy) = &mut self.fuzzy else {
            return;
        };
        let ranges = fuzzy.highlights(&self.query, name);
        if !ranges.is_empty() {
            self.highlights.insert(id.to_string(), ranges);
        }
    }

    /// The characters each matched name had matched, by the row id given.
    pub(crate) fn into_highlights(self) -> HashMap<String, Vec<Range<usize>>> {
        self.highlights
    }

    // Substring, not fuzzy: these are searched for a word like `bigint` or
    // `plpgsql`, and as a subsequence a type signature matches nearly anything.
    fn signature_matches(&self, routine: &Routine) -> bool {
        [
            &routine.identity_arguments,
            &routine.result_type,
            &routine.language,
        ]
        .into_iter()
        .any(|field| field.to_lowercase().contains(&self.lowercase))
    }
}

pub fn tree(catalog: &Catalog, filter: &str) -> ExplorerTree {
    let mut builder = Builder::new(filter);
    let mut tables_left_out = HashMap::new();
    let mut category_sizes = HashMap::new();

    let items = catalog
        .by_name()
        .into_iter()
        .filter_map(|(schema_index, schema)| {
            let id = schema_row(&schema.name);
            let schema_matches = builder.name_matches(&id, &schema.name);
            let mut groups = Vec::new();
            // Noted before the schema can be left out, which a search that
            // matches nothing in it does; a count says it only unsearched.
            let hidden = catalog.hidden_in(&schema.name);
            if hidden > 0 {
                tables_left_out.insert(id.clone(), hidden);
            }

            let partitions = partitions_by_parent(schema);
            let nested: HashSet<usize> = partitions.values().flatten().copied().collect();

            for (kind, label) in RELATION_CATEGORIES {
                let children = schema
                    .relations
                    .iter()
                    .enumerate()
                    // A partition is drawn under its parent instead, whatever
                    // category its own kind would put it in.
                    .filter(|(relation_index, relation)| {
                        relation.kind == kind && !nested.contains(relation_index)
                    })
                    .filter_map(|(relation_index, _)| {
                        relation_item(
                            &mut builder,
                            schema,
                            schema_index,
                            relation_index,
                            &partitions,
                            schema_matches,
                        )
                    })
                    .collect::<Vec<_>>();

                if !children.is_empty() {
                    let row = category(label, &schema.name, children);
                    if let Some(size) = total_size(&builder.leaves, &row.children) {
                        category_sizes.insert(row.id.to_string(), size);
                    }
                    groups.push(row);
                }
            }

            for (kind, label) in ROUTINE_CATEGORIES {
                let children = schema
                    .routines
                    .iter()
                    .enumerate()
                    .filter(|(_, routine)| routine.kind == kind)
                    .filter_map(|(routine_index, routine)| {
                        let name_matches = builder.matches(&routine.name);
                        if !(schema_matches || name_matches || builder.signature_matches(routine)) {
                            return None;
                        }
                        let id = routine_row(&schema.name, routine);
                        if name_matches {
                            builder.mark(&id, &routine.name);
                        }
                        builder.leaves.insert(
                            id.clone(),
                            ExplorerLeaf {
                                target: ExplorerTarget::Routine {
                                    schema_index,
                                    routine_index,
                                },
                                kind: ObjectKind::Routine(kind),
                                size: None,
                            },
                        );
                        Some(TreeItem::new(
                            id,
                            format!("{}({})", routine.name, routine.identity_arguments),
                        ))
                    })
                    .collect::<Vec<_>>();

                if !children.is_empty() {
                    groups.push(category(label, &schema.name, children));
                }
            }

            let sequences = schema
                .sequences
                .iter()
                .enumerate()
                .filter_map(|(sequence_index, name)| {
                    let name_matches = builder.matches(name);
                    if !(name_matches || schema_matches) {
                        return None;
                    }
                    let id = sequence_row(&schema.name, name);
                    if name_matches {
                        builder.mark(&id, name);
                    }
                    builder.leaves.insert(
                        id.clone(),
                        ExplorerLeaf {
                            target: ExplorerTarget::Sequence {
                                schema_index,
                                sequence_index,
                            },
                            kind: ObjectKind::Sequence,
                            size: None,
                        },
                    );
                    Some(TreeItem::new(id, name.clone()))
                })
                .collect::<Vec<_>>();
            if !sequences.is_empty() {
                groups.push(category("Sequences", &schema.name, sequences));
            }

            if !schema_matches && groups.is_empty() {
                return None;
            }
            // A schema whose relations are not read yet holds one row saying
            // so until its row is opened and they are.
            if let Some(failed) = catalog.unread.get(&schema.name) {
                let text = failed.as_deref().unwrap_or(crate::sidebar::loading_label());
                groups.insert(
                    0,
                    TreeItem::new(unread_row(&schema.name), text.to_string()).disabled(true),
                );
            }

            Some(
                TreeItem::new(id, schema.name.clone())
                    .expanded(true)
                    .children(groups),
            )
        })
        .collect();

    ExplorerTree {
        items,
        leaves: builder.leaves,
        highlights: builder.highlights,
        shortcuts: HashMap::new(),
        left_out: catalog.left_out,
        tables_left_out,
        category_sizes,
    }
}

/// How the Files group orders its rows, app-wide. Neither moves a row when
/// a file is opened or saved again, so a click never lands on a row the
/// list has just moved under the pointer. Nothing is ordered by a file's
/// dates on disk: a save replaces the file, which resets its creation time
/// and moves its modification time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FilesOrder {
    /// Every row by its label, without case.
    #[default]
    Name,
    /// The recent files in the order each entered the list, oldest first,
    /// then the rest by name.
    Added,
}

impl FilesOrder {
    pub const ALL: [FilesOrder; 2] = [FilesOrder::Name, FilesOrder::Added];

    /// How `profiles.toml` spells it.
    pub fn slug(self) -> &'static str {
        match self {
            FilesOrder::Name => "name",
            FilesOrder::Added => "added",
        }
    }

    /// The order a stored slug names; none, or one this build does not know,
    /// is by name.
    pub fn from_slug(slug: Option<&str>) -> Self {
        Self::ALL
            .into_iter()
            .find(|order| Some(order.slug()) == slug)
            .unwrap_or_default()
    }

    pub fn label(self) -> &'static str {
        match self {
            FilesOrder::Name => crate::i18n::t("explorer.sort_by_name"),
            FilesOrder::Added => crate::i18n::t("explorer.sort_by_date_added"),
        }
    }
}

/// The Files group: every file in `files` and saved query in `queries` whose
/// name the filter keeps, or no row at all when it keeps none, in `order`
/// (`files` as `Profile::listed_files` gives them, `queries` by name). Only
/// the names are matched: a filter that matched the group's own label would
/// keep every row for typing `f`. A file shares its name with another listed
/// only alongside its folder's name.
pub fn files(
    files: &[PathBuf],
    queries: &[String],
    filter: &str,
    order: FilesOrder,
) -> ExplorerTree {
    let mut builder = Builder::new(filter);
    let file_rows = files
        .iter()
        .map(|path| file_row(path))
        .zip(file_labels(files));
    let query_rows = queries
        .iter()
        .map(|name| (query_row(name), query_file_name(name)));
    let mut rows: Vec<(String, String)> = file_rows.chain(query_rows).collect();
    if order == FilesOrder::Name {
        rows.sort_by_cached_key(|(_, label)| label.to_lowercase());
    }
    let children: Vec<TreeItem> = rows
        .into_iter()
        .filter_map(|(id, label)| {
            builder
                .name_matches(&id, &label)
                .then(|| TreeItem::new(id, label))
        })
        .collect();
    let items = match children.is_empty() {
        true => Vec::new(),
        false => vec![
            TreeItem::new(FILES_GROUP, crate::i18n::t("sidebar.files"))
                .expanded(true)
                .children(children),
        ],
    };
    ExplorerTree {
        items,
        leaves: HashMap::new(),
        highlights: builder.highlights,
        shortcuts: HashMap::new(),
        left_out: 0,
        tables_left_out: HashMap::new(),
        category_sizes: HashMap::new(),
    }
}

/// Each of `files` by its name, and by its folder too where another listed
/// beside it has the same name.
pub fn file_labels(files: &[PathBuf]) -> Vec<String> {
    if let [only] = files {
        return vec![crate::sql_file::file_name(only)];
    }
    let paths = files.iter().map(PathBuf::as_path);
    paths.clone().map(file_labeler(paths)).collect()
}

/// Labels for a batch of files, disambiguated against the whole listing.
/// Build the index only if needed: a strip can show no file tabs even when
/// other profiles have files open.
pub(crate) fn file_labeler<'a>(
    listed: impl Iterator<Item = &'a Path> + 'a,
) -> impl Fn(&Path) -> String + 'a {
    let names = std::cell::LazyCell::new(move || {
        let mut names = HashMap::with_capacity(listed.size_hint().0);
        for path in listed {
            // Repeated copies of the same path need no folder. None means
            // two distinct paths share this display name.
            let first = names
                .entry(crate::sql_file::file_name(path))
                .or_insert(Some(path));
            if *first != Some(path) {
                *first = None;
            }
        }
        names
    });
    move |path| {
        let own = crate::sql_file::file_name(path);
        let shared = names.get(&own).is_some_and(|first| *first != Some(path));
        qualified_file_label(path, own, shared)
    }
}

/// `path` by its name, and by its folder too where another of `listed` has
/// the same name.
pub fn file_label<'a>(path: &Path, mut listed: impl Iterator<Item = &'a Path>) -> String {
    let name = crate::sql_file::file_name;
    let own = name(path);
    let shared = listed.any(|other| other != path && name(other) == own);
    qualified_file_label(path, own, shared)
}

fn qualified_file_label(path: &Path, own: String, shared: bool) -> String {
    match path.parent().and_then(Path::file_name) {
        Some(folder) if shared => format!("{own} — {}", folder.to_string_lossy()),
        _ => own,
    }
}

/// A saved query by its file's name, as the files listed beside it are.
pub fn query_file_name(name: &str) -> String {
    format!("{name}.sql")
}

/// The id of the sidebar's Pinned group, listed above everything else.
pub const PINNED_GROUP: &str = "pinned";

/// A folder's row id. The name follows its length, so no name can run on
/// into the id of a row under it: a folder is called whatever was typed, `/`
/// included.
pub fn folder_row(name: &str) -> String {
    format!("folder:{}:{name}", name.len())
}

/// The id of a row listed under `parent`. A shortcut repeats a row listed
/// elsewhere, and an id may be in the tree only once.
fn nested_row(parent: &str, row: &str) -> String {
    format!("{parent}/{row}")
}

/// What a folder or the Pinned group lists: a shortcut, so the row it
/// repeats stays where it is.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Member {
    /// A saved query, by name alone: queries are the profile's, not a
    /// database's.
    Query(String),
    Object(ObjectRef),
}

impl Member {
    /// Its id under a folder or the Pinned group: everything it is named by,
    /// so no two members are one row. The database's length keeps a name
    /// with a `/` from running into the rest.
    fn id(&self) -> String {
        match self {
            Member::Query(name) => query_row(name),
            Member::Object(object) => {
                let database = object
                    .database
                    .as_deref()
                    .map_or_else(String::new, |database| {
                        format!("database:{}:{database}/", database.len())
                    });
                format!("{database}{}-{}", object.kind.slug(), object.row())
            }
        }
    }
}

/// A database object by name, as a restored tab is, so a shortcut outlives
/// the catalog it was made from.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ObjectRef {
    /// Where the catalog is one database's (`Target::catalog_is_per_database`),
    /// the database it is in: `public.users` is in every Postgres database.
    /// `None` where every database is a schema of the catalog already.
    pub database: Option<String>,
    pub schema: String,
    /// A routine's name and arguments, as its row and its tab are named.
    pub name: String,
    pub kind: ObjectKind,
}

/// The database a shortcut names its objects by.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShortcutDatabase {
    /// None: the catalog lists every database as a schema.
    Unnamed,
    /// The one the catalog is of.
    On(String),
    /// The catalog is one database's and which is not known yet. Nothing is
    /// matched or made then: a shortcut made without its database would open
    /// the same schema and name in whatever database came next.
    Unknown,
}

impl ObjectRef {
    fn row(&self) -> String {
        match self.kind {
            ObjectKind::Relation(_) => relation_row(&self.schema, &self.name),
            ObjectKind::Routine(kind) => routine_id(kind, &self.schema, &self.name),
            ObjectKind::Sequence => sequence_row(&self.schema, &self.name),
        }
    }

    /// Its row in `catalog`, or `None` for one the catalog does not list.
    fn leaf(&self, catalog: &Catalog) -> Option<ExplorerLeaf> {
        let (schema_index, schema) = catalog
            .schemas
            .iter()
            .enumerate()
            .find(|(_, schema)| schema.name == self.schema)?;
        match self.kind {
            ObjectKind::Relation(kind) => schema
                .relations
                .iter()
                .position(|relation| relation.kind == kind && relation.name == self.name)
                .map(|relation_index| {
                    let relation = &schema.relations[relation_index];
                    ExplorerLeaf {
                        target: ExplorerTarget::Relation {
                            schema_index,
                            relation_index,
                        },
                        kind: ObjectKind::Relation(relation.kind),
                        size: relation.size,
                    }
                }),
            ObjectKind::Routine(kind) => schema
                .routines
                .iter()
                .position(|routine| {
                    routine.kind == kind
                        && crate::session::matches_routine_name(routine, &self.name)
                })
                .map(|routine_index| ExplorerLeaf {
                    target: ExplorerTarget::Routine {
                        schema_index,
                        routine_index,
                    },
                    kind: self.kind,
                    size: None,
                }),
            ObjectKind::Sequence => schema
                .sequences
                .iter()
                .position(|sequence| *sequence == self.name)
                .map(|sequence_index| ExplorerLeaf {
                    target: ExplorerTarget::Sequence {
                        schema_index,
                        sequence_index,
                    },
                    kind: ObjectKind::Sequence,
                    size: None,
                }),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Pin {
    Member(Member),
    /// A folder, by name. Pinned, it is listed in the Pinned group instead of
    /// among the folders.
    Folder(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Folder {
    pub name: String,
    /// In the order they were added.
    pub members: Vec<Member>,
}

/// A connection's folders and pins. Shortcuts to rows the explorer lists
/// anyway, so deleting a folder loses nothing but the grouping.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Shortcuts {
    pub folders: Vec<Folder>,
    /// In the order they were pinned.
    pub pins: Vec<Pin>,
}

impl Shortcuts {
    pub fn folder(&self, name: &str) -> Option<&Folder> {
        self.folders.iter().find(|folder| folder.name == name)
    }

    pub fn holds(&self, folder: &str, member: &Member) -> bool {
        self.folder(folder)
            .is_some_and(|folder| folder.members.iter().any(|held| held == member))
    }

    /// Puts `member` in `folder`, or takes it out if it is in already.
    pub fn toggle(&mut self, folder: &str, member: Member) {
        let Some(folder) = self.folders.iter_mut().find(|held| held.name == folder) else {
            return;
        };
        match folder.members.iter().position(|held| *held == member) {
            Some(at) => _ = folder.members.remove(at),
            None => folder.members.push(member),
        }
    }

    pub fn pinned(&self, pin: &Pin) -> bool {
        self.pins.contains(pin)
    }

    pub fn toggle_pin(&mut self, pin: Pin) {
        match self.pins.iter().position(|held| *held == pin) {
            Some(at) => _ = self.pins.remove(at),
            None => self.pins.push(pin),
        }
    }

    /// A name no folder has, for one made before it is named.
    pub fn unused_name(&self) -> String {
        (1..)
            .map(|n| match n {
                1 => "New Folder".to_string(),
                n => format!("New Folder {n}"),
            })
            .find(|name| folder_name_refusal(name, None, &self.folders).is_none())
            .expect("the names run out before the folders do")
    }

    pub fn add_folder(&mut self, name: &str) -> Result<(), String> {
        if let Some(refusal) = folder_name_refusal(name, None, &self.folders) {
            return Err(refusal);
        }
        self.folders.push(Folder {
            name: name.to_string(),
            members: Vec::new(),
        });
        Ok(())
    }

    /// Renames a folder, and its pin with it.
    pub fn rename_folder(&mut self, from: &str, to: &str) -> Result<(), String> {
        if let Some(refusal) = folder_name_refusal(to, Some(from), &self.folders) {
            return Err(refusal);
        }
        for folder in self.folders.iter_mut().filter(|folder| folder.name == from) {
            folder.name = to.to_string();
        }
        for pin in &mut self.pins {
            if let Pin::Folder(name) = pin
                && name == from
            {
                *name = to.to_string();
            }
        }
        Ok(())
    }

    pub fn delete_folder(&mut self, name: &str) {
        self.folders.retain(|folder| folder.name != name);
        self.pins
            .retain(|pin| !matches!(pin, Pin::Folder(held) if held == name));
    }

    /// Follows a saved query to its new name, wherever it is listed.
    pub fn rename_query(&mut self, from: &str, to: &str) {
        let pinned = self.pins.iter_mut().filter_map(|pin| match pin {
            Pin::Member(member) => Some(member),
            Pin::Folder(_) => None,
        });
        for member in self
            .folders
            .iter_mut()
            .flat_map(|folder| &mut folder.members)
            .chain(pinned)
        {
            if let Member::Query(name) = member
                && name == from
            {
                *name = to.to_string();
            }
        }
    }

    /// Takes a deleted saved query out of every folder and the pins.
    pub fn forget_query(&mut self, name: &str) {
        let gone = Member::Query(name.to_string());
        for folder in &mut self.folders {
            folder.members.retain(|member| *member != gone);
        }
        self.pins.retain(|pin| *pin != Pin::Member(gone.clone()));
    }

    /// What a duplicate of the connection starts with: everything but the
    /// saved queries, which a duplicate does not copy.
    pub fn duplicated(&self) -> Self {
        let object = |member: &Member| matches!(member, Member::Object(_));
        Self {
            folders: self
                .folders
                .iter()
                .map(|folder| Folder {
                    name: folder.name.clone(),
                    members: folder
                        .members
                        .iter()
                        .filter(|m| object(m))
                        .cloned()
                        .collect(),
                })
                .collect(),
            pins: self
                .pins
                .iter()
                .filter(|pin| !matches!(pin, Pin::Member(member) if !object(member)))
                .cloned()
                .collect(),
        }
    }

    /// Drops `dragged`, taken from where `from` lists it (`None` for the
    /// schemas and the saved queries), on `landing`. Out of one folder into
    /// another is a move; from anywhere else it adds a shortcut and leaves the
    /// row it came from, since the schemas never stop listing what they list.
    pub fn drop_on(&mut self, dragged: &Pin, from: Option<&Container>, landing: &Landing) {
        let (target, beside) = match (landing, dragged) {
            (Landing::Pinned, _) => {
                if !self.pinned(dragged) {
                    self.pins.push(dragged.clone());
                }
                return;
            }
            (
                Landing::Beside {
                    container: Container::Pinned,
                    row,
                    after,
                },
                _,
            ) => {
                place(&mut self.pins, dragged, row, *after);
                return;
            }
            (Landing::Folder(target), Pin::Member(_)) => (target, None),
            (
                Landing::Beside {
                    container: Container::Folder(target),
                    row: Pin::Member(row),
                    after,
                },
                Pin::Member(_),
            ) => (target, Some((row, *after))),
            _ => return,
        };
        let Pin::Member(member) = dragged else {
            return;
        };
        let Some(folder) = self.folders.iter_mut().find(|held| held.name == *target) else {
            return;
        };
        match beside {
            Some((row, after)) => {
                if !place(&mut folder.members, member, row, after) {
                    return;
                }
            }
            None if !folder.members.contains(member) => folder.members.push(member.clone()),
            None => {}
        }
        if let Some(Container::Folder(source)) = from
            && source != target
            && let Some(source) = self.folders.iter_mut().find(|held| held.name == *source)
        {
            source.members.retain(|held| held != member);
        }
    }
}

/// Where a shortcut's row is listed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Container {
    Folder(String),
    Pinned,
}

/// Where a dragged row is dropped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Landing {
    /// On a folder's own row: into it.
    Folder(String),
    /// On the Pinned group's own row.
    Pinned,
    /// On a row listed in a folder or the Pinned group, which puts it before
    /// or after that row.
    Beside {
        container: Container,
        row: Pin,
        after: bool,
    },
}

/// Puts `item` before or after `row` in `list`, out of wherever it was in it.
/// False when `row` is not in `list`.
fn place<T: Clone + PartialEq>(list: &mut Vec<T>, item: &T, row: &T, after: bool) -> bool {
    if !list.contains(row) {
        return false;
    }
    if item != row {
        list.retain(|held| held != item);
        let at = list
            .iter()
            .position(|held| held == row)
            .expect("only the item was taken out");
        list.insert(at + usize::from(after), item.clone());
    }
    true
}

/// Where `dragged` lands dropped on the row `row`, which `shortcut` stands
/// for, or `None` when it cannot. A folder holds no folders, so a folder
/// dropped on a pinned one is reordered among the pins instead.
pub fn landing(
    row: &str,
    shortcut: Option<&Shortcut>,
    dragged: &Pin,
    after: bool,
) -> Option<Landing> {
    if row == PINNED_GROUP {
        return Some(Landing::Pinned);
    }
    match (shortcut?, dragged) {
        (Shortcut::Folder(name), Pin::Member(_)) => Some(Landing::Folder(name.clone())),
        (shortcut @ Shortcut::Folder(name), Pin::Folder(_)) => {
            (shortcut.container(row) == Some(Container::Pinned)).then(|| Landing::Beside {
                container: Container::Pinned,
                row: Pin::Folder(name.clone()),
                after,
            })
        }
        (
            Shortcut::Member {
                folder: Some(_), ..
            },
            Pin::Folder(_),
        ) => None,
        (shortcut @ Shortcut::Member { member, .. }, _) => Some(Landing::Beside {
            container: shortcut.container(row)?,
            row: Pin::Member(member.clone()),
            after,
        }),
    }
}

/// The same validity and case folding on restore as on creation or rename.
pub(crate) fn folder_name_key(name: &str) -> Result<String, &'static str> {
    if name.is_empty() {
        return Err(crate::i18n::t("explorer.a_folder_needs_a_name"));
    }
    Ok(name.to_lowercase())
}

/// Why `name` cannot be a folder's, if it cannot. `keeping` is the folder's
/// own name on a rename, which it may keep in another case.
pub fn folder_name_refusal(
    name: &str,
    keeping: Option<&str>,
    folders: &[Folder],
) -> Option<String> {
    let key = match folder_name_key(name) {
        Ok(key) => key,
        Err(reason) => return Some(reason.into()),
    };
    // Any case, as saved queries are: two folders that differ only by case
    // sort as one and read as one.
    folders
        .iter()
        .find(|folder| {
            Some(folder.name.as_str()) != keeping
                && folder_name_key(&folder.name).is_ok_and(|held| held == key)
        })
        .map(|folder| {
            crate::i18n::tf(
                "explorer.a_folder_named_already_exists",
                &[("folder_name", &folder.name)],
            )
        })
}

/// What a row in a folder or the Pinned group stands for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Shortcut {
    Folder(String),
    Member {
        member: Member,
        /// The folder it is listed in, or `None` for a pin.
        folder: Option<String>,
        /// In neither the catalog nor the saved queries: dropped, renamed, or
        /// out of the connecting role's sight. Kept, and drawn greyed, since
        /// it may well come back.
        missing: bool,
        /// In a schema or database the connection's filter hides, so the
        /// narrowed catalog does not list it, which says nothing about
        /// whether it exists. A relation is not missing then and opens by its
        /// name all the same; a routine, whose tab needs the catalog's body,
        /// stays greyed as a missing one does, and both say why.
        hidden: bool,
    },
}

impl Shortcut {
    /// Where its row, `row`, is listed: a pinned folder is told from one that
    /// is not only by where its row is.
    pub fn container(&self, row: &str) -> Option<Container> {
        match self {
            Shortcut::Folder(name) => {
                (row == nested_row(PINNED_GROUP, &folder_row(name))).then_some(Container::Pinned)
            }
            Shortcut::Member { folder, .. } => {
                Some(folder.clone().map_or(Container::Pinned, Container::Folder))
            }
        }
    }

    /// What it carries when its row is dragged.
    pub fn pin(&self) -> Pin {
        match self {
            Shortcut::Folder(name) => Pin::Folder(name.clone()),
            Shortcut::Member { member, .. } => Pin::Member(member.clone()),
        }
    }

    /// The saved query the row opens, which a missing one does not.
    pub fn query(&self) -> Option<&str> {
        match self {
            Shortcut::Member {
                member: Member::Query(name),
                missing: false,
                ..
            } => Some(name),
            _ => None,
        }
    }

    /// The relation a member the filter hides names, which opens by its
    /// name without the catalog listing it.
    pub fn hidden_relation(&self) -> Option<(&ObjectRef, RelationKind)> {
        match self {
            Shortcut::Member {
                member: Member::Object(object),
                hidden: true,
                ..
            } => match object.kind {
                ObjectKind::Relation(kind) => Some((object, kind)),
                _ => None,
            },
            _ => None,
        }
    }

    /// The row in the schema tree or the Files group it repeats.
    fn repeats(&self) -> Option<String> {
        match self {
            Shortcut::Folder(_) => None,
            Shortcut::Member {
                member: Member::Query(name),
                ..
            } => Some(query_row(name)),
            Shortcut::Member {
                member: Member::Object(object),
                ..
            } => Some(object.row()),
        }
    }
}

/// The Pinned group, when anything is pinned, then every folder not pinned,
/// by name. The filter is the schema tree's: a folder whose name matches keeps
/// every member, otherwise it keeps those whose names match and goes when none
/// do. The group's own label is never matched, as the Files group's is not.
///
/// Where the catalog is one database's, a member of another is left out
/// rather than greyed, since it is not missing, only elsewhere, and so is
/// every member with a database while which one is open is not known. One
/// without a database there is greyed: it cannot say which it was made in.
///
/// A member in a schema `shown` leaves out is hidden rather than missing:
/// the narrowed catalog not listing it says nothing about whether it exists.
pub fn shortcuts(
    shortcuts: &Shortcuts,
    catalog: Option<&Catalog>,
    queries: &[String],
    database: &ShortcutDatabase,
    shown: &Shown,
    filter: &str,
) -> ExplorerTree {
    let mut build = ShortcutBuilder {
        builder: Builder::new(filter),
        rows: HashMap::new(),
        catalog,
        queries,
        // A single pin needs no separate pass to check the library order.
        binary_lookup: (shortcuts.pins.len() <= 1 && shortcuts.folders.is_empty()).then_some(false),
        database,
        shown,
    };
    let pinned: Vec<TreeItem> = shortcuts
        .pins
        .iter()
        .filter_map(|pin| match pin {
            Pin::Member(member) => build.member(PINNED_GROUP, None, member, false),
            Pin::Folder(name) => {
                let folder = shortcuts.folder(name)?;
                build.folder(Some(PINNED_GROUP), folder)
            }
        })
        .collect();
    let mut folders: Vec<&Folder> = shortcuts
        .folders
        .iter()
        .filter(|folder| !shortcuts.pinned(&Pin::Folder(folder.name.clone())))
        .collect();
    folders.sort_by_cached_key(|folder| folder.name.to_lowercase());

    let mut items = Vec::new();
    if !pinned.is_empty() {
        items.push(
            TreeItem::new(PINNED_GROUP, crate::i18n::t("sidebar.pinned"))
                .expanded(true)
                .children(pinned),
        );
    }
    items.extend(
        folders
            .into_iter()
            .filter_map(|folder| build.folder(None, folder)),
    );
    ExplorerTree {
        items,
        leaves: build.builder.leaves,
        highlights: build.builder.highlights,
        shortcuts: build.rows,
        left_out: 0,
        tables_left_out: HashMap::new(),
        category_sizes: HashMap::new(),
    }
}

struct ShortcutBuilder<'a> {
    builder: Builder,
    rows: HashMap<String, Shortcut>,
    catalog: Option<&'a Catalog>,
    queries: &'a [String],
    binary_lookup: Option<bool>,
    database: &'a ShortcutDatabase,
    shown: &'a Shown,
}

impl ShortcutBuilder<'_> {
    // The store sorts the library. Check that once per build, and only if a
    // query is pinned or in a folder. Other callers may supply any order.
    fn has_query(&mut self, name: &String) -> bool {
        if *self
            .binary_lookup
            .get_or_insert_with(|| self.queries.is_sorted())
        {
            self.queries.binary_search(name).is_ok()
        } else {
            self.queries.contains(name)
        }
    }

    fn folder(&mut self, parent: Option<&str>, folder: &Folder) -> Option<TreeItem> {
        let id = match parent {
            Some(parent) => nested_row(parent, &folder_row(&folder.name)),
            None => folder_row(&folder.name),
        };
        let matched = self.builder.name_matches(&id, &folder.name);
        let children: Vec<TreeItem> = folder
            .members
            .iter()
            .filter_map(|member| self.member(&id, Some(&folder.name), member, matched))
            .collect();
        if !matched && children.is_empty() {
            return None;
        }
        self.rows
            .insert(id.clone(), Shortcut::Folder(folder.name.clone()));
        Some(
            TreeItem::new(id, folder.name.clone())
                .expanded(true)
                .children(children),
        )
    }

    fn member(
        &mut self,
        parent: &str,
        folder: Option<&str>,
        member: &Member,
        inherited: bool,
    ) -> Option<TreeItem> {
        let id = nested_row(parent, &member.id());
        let (label, leaf, present, hidden) = match member {
            Member::Query(name) => (query_file_name(name), None, self.has_query(name), false),
            Member::Object(object) => {
                let here = match (self.database, object.database.as_deref()) {
                    (ShortcutDatabase::Unnamed, _) => true,
                    (ShortcutDatabase::On(on), Some(of)) if on == of => true,
                    (ShortcutDatabase::On(_) | ShortcutDatabase::Unknown, Some(_)) => return None,
                    (ShortcutDatabase::On(_) | ShortcutDatabase::Unknown, None) => false,
                };
                let leaf = here
                    .then(|| self.catalog.and_then(|catalog| object.leaf(catalog)))
                    .flatten();
                // Every member drawn here is of the own database, so its
                // schema, and a relation's name in that schema's table list,
                // are matched as the own catalog's are.
                let relation =
                    matches!(object.kind, ObjectKind::Relation(_)).then_some(object.name.as_str());
                let hidden = here
                    && leaf.is_none()
                    && !self.shown.lists_object(None, &object.schema, relation);
                let opens = hidden && matches!(object.kind, ObjectKind::Relation(_));
                (object.name.clone(), leaf, leaf.is_some() || opens, hidden)
            }
        };
        // A routine's label carries its arguments; only its name is matched,
        // as in the schema tree.
        let name = match member {
            Member::Object(ObjectRef {
                kind: ObjectKind::Routine(_),
                ..
            }) => label.split('(').next().unwrap_or(&label),
            _ => &label,
        };
        if !(self.builder.name_matches(&id, name) || inherited) {
            return None;
        }
        if let Some(leaf) = leaf {
            self.builder.leaves.insert(id.clone(), leaf);
        }
        self.rows.insert(
            id.clone(),
            Shortcut::Member {
                member: member.clone(),
                folder: folder.map(str::to_string),
                missing: !present,
                hidden,
            },
        );
        Some(TreeItem::new(id, label))
    }
}

/// Every schema's partitions, by the name of the relation they hang under.
/// Built once per schema rather than searched per relation: a table split a
/// thousand ways is the case this whole feature exists for.
fn partitions_by_parent(schema: &Schema) -> HashMap<&str, Vec<usize>> {
    if !schema
        .relations
        .iter()
        .any(|relation| relation.partition_of.is_some())
    {
        return HashMap::new();
    }
    let names: HashSet<&str> = schema
        .relations
        .iter()
        .map(|relation| relation.name.as_str())
        .collect();
    let mut partitions: HashMap<&str, Vec<usize>> = HashMap::new();

    for (index, relation) in schema.relations.iter().enumerate() {
        // A parent the catalog did not list -- a permission the connecting
        // role lacks is enough -- leaves the child flat rather than nowhere.
        if let Some(parent) = relation
            .partition_of
            .as_deref()
            .filter(|parent| names.contains(parent))
        {
            partitions.entry(parent).or_default().push(index);
        }
    }

    partitions
}

/// One relation row and the partitions under it, recursively: a partition can
/// itself be partitioned, and a sub-partition that fell out of the tree would
/// be a relation the sidebar simply never shows.
///
/// `inherited` is a match already made by something above — the schema, or a
/// parent whose name the filter matched — which is what makes a filter on a
/// partitioned table keep all of its partitions.
fn relation_item(
    builder: &mut Builder,
    schema: &Schema,
    schema_index: usize,
    relation_index: usize,
    partitions: &HashMap<&str, Vec<usize>>,
    inherited: bool,
) -> Option<TreeItem> {
    let relation = &schema.relations[relation_index];
    // Most rows in a large schema miss a typed filter. Build an id only
    // after the row (or one of its partitions) earns a place in the tree.
    let name_matches = builder.matches(&relation.name);
    let matched = name_matches || inherited;

    let children: Vec<TreeItem> = partitions
        .get(relation.name.as_str())
        .into_iter()
        .flatten()
        .filter_map(|&index| {
            relation_item(builder, schema, schema_index, index, partitions, matched)
        })
        .collect();

    if !matched && children.is_empty() {
        return None;
    }

    let id = relation_row(&schema.name, &relation.name);
    if name_matches {
        builder.mark(&id, &relation.name);
    }
    builder.leaves.insert(
        id.clone(),
        ExplorerLeaf {
            target: ExplorerTarget::Relation {
                schema_index,
                relation_index,
            },
            kind: ObjectKind::Relation(relation.kind),
            size: relation.size,
        },
    );

    // Collapsed is the point: nesting a hundred partitions only helps if the
    // parent stays one row. The exception is a filter that reached past the
    // parent to match a partition, which has to show what it found.
    Some(
        TreeItem::new(id, relation.name.clone())
            .expanded(!matched)
            .children(children),
    )
}

/// The sizes of `rows` added up, of those whose size is known, or `None` when
/// none is. Only the rows themselves: a partition is drawn under its parent,
/// whose size already holds it.
fn total_size(leaves: &HashMap<String, ExplorerLeaf>, rows: &[TreeItem]) -> Option<u64> {
    rows.iter()
        .filter_map(|row| leaves.get(row.id.as_str())?.size)
        .reduce(u64::saturating_add)
}

pub(crate) fn category_display_label(label: &'static str) -> &'static str {
    match label {
        "Tables" => crate::i18n::t("sidebar.tables"),
        "Partitioned Tables" => crate::i18n::t("sidebar.partitioned_tables"),
        "Views" => crate::i18n::t("sidebar.views"),
        "Materialized Views" => crate::i18n::t("sidebar.materialized_views"),
        "Foreign Tables" => crate::i18n::t("sidebar.foreign_tables"),
        "Dictionaries" => crate::i18n::t("sidebar.dictionaries"),
        "Functions" => crate::i18n::t("sidebar.functions"),
        "Procedures" => crate::i18n::t("sidebar.procedures"),
        "Sequences" => crate::i18n::t("sidebar.sequences"),
        other => other,
    }
}

fn category(label: &'static str, schema: &str, children: Vec<TreeItem>) -> TreeItem {
    TreeItem::new(
        format!("category-{label}-{schema}"),
        category_display_label(label),
    )
    .expanded(true)
    .children(children)
}

pub fn preview_sql(
    engine: Engine,
    schema: &str,
    relation: &str,
    filter: &str,
    limit: Option<usize>,
    offset: usize,
) -> String {
    match engine.syntax() {
        Syntax::Sql => sql_preview(engine.spec(), schema, relation, filter, limit, offset),
        Syntax::Mongo => mql::browse::find_preview(relation, filter, limit, offset),
        // No limit or offset to write: see `Engine::pages`.
        Syntax::Redis => redis_cmd::browse::preview(filter),
    }
}

pub(crate) fn sql_preview(
    spec: &EngineSpec,
    schema: &str,
    relation: &str,
    filter: &str,
    limit: Option<usize>,
    offset: usize,
) -> String {
    let mut sql = format!(
        "SELECT *{}",
        from_where(&spec.qualified(schema, relation), filter)
    );
    let Some(limit) = limit else {
        return sql;
    };
    sql.push_str(&format!(" LIMIT {limit}"));
    // `OFFSET` after `LIMIT`: the one order all three engines accept, and the
    // one the statement grammar reads -- it nests `offset` inside the `limit`
    // node, which is what keeps a paged preview sortable. A zero offset is
    // omitted rather than written, so the first page's statement is the
    // statement previews have always run.
    if offset > 0 {
        sql.push_str(&format!(" OFFSET {offset}"));
    }
    sql
}

/// `None` where no command reads a hundred rows: a Redis `SCAN` has no limit.
pub fn select_top_sql(engine: Engine, schema: &str, relation: &str) -> Option<String> {
    Some(match engine.syntax() {
        Syntax::Sql => {
            let spec = engine.spec();
            match spec.sql.select_top {
                SelectTop::Limit => sql_preview(spec, schema, relation, "", Some(100), 0),
                SelectTop::Top => {
                    format!("SELECT TOP 100 * FROM {}", spec.qualified(schema, relation))
                }
                SelectTop::FetchFirst => format!(
                    "SELECT * FROM {} FETCH FIRST 100 ROWS ONLY",
                    spec.qualified(schema, relation)
                ),
            }
        }
        Syntax::Mongo => mql::browse::find_preview(relation, "", Some(100), 0),
        Syntax::Redis => return None,
    })
}

/// `None` where the relation cannot be dropped apart from its database: a
/// Redis keyspace is the database's own.
pub fn drop_sql(
    engine: Engine,
    schema: &str,
    relation: &str,
    kind: RelationKind,
) -> Option<String> {
    let keyword = match (engine.syntax(), kind) {
        (Syntax::Mongo, _) => return Some(format!("{}.drop()", mql::browse::handle(relation))),
        (Syntax::Redis, _) => return None,
        (Syntax::Sql, RelationKind::Table | RelationKind::PartitionedTable) => "TABLE",
        (Syntax::Sql, RelationKind::View) => "VIEW",
        (Syntax::Sql, RelationKind::Dictionary) => "DICTIONARY",
        (Syntax::Sql, RelationKind::MaterializedView) => {
            match engine.spec().sql.materialized_view {
                MaterializedViewDrop::MaterializedView => "MATERIALIZED VIEW",
                MaterializedViewDrop::View => "VIEW",
            }
        }
        (Syntax::Sql, RelationKind::ForeignTable) => match engine.spec().sql.foreign_table {
            ForeignTable::Foreign => "FOREIGN TABLE",
            ForeignTable::External => "EXTERNAL TABLE",
            ForeignTable::Table => "TABLE",
        },
    };
    Some(format!(
        "DROP {keyword} {};",
        engine.qualified(schema, relation)
    ))
}

pub fn truncate_sql(engine: Engine, schema: &str, relation: &str) -> String {
    let qualified = engine.qualified(schema, relation);
    match engine.syntax() {
        Syntax::Sql => match engine.spec().sql.truncate {
            Truncate::Truncate => format!("TRUNCATE TABLE {qualified};"),
            Truncate::DeleteFrom => format!("DELETE FROM {qualified};"),
        },
        Syntax::Mongo => format!("{}.deleteMany({{}})", mql::browse::handle(relation)),
        Syntax::Redis => "FLUSHDB".into(),
    }
}

/// What a relation's menu copies, in its two groups: the label, and the text,
/// or `None` for the DDL, which only the server can give. The palette offers
/// the same rows for the tab in front, so the two cannot disagree on which.
pub fn relation_copies(
    target: Target,
    schema: &str,
    relation: &str,
    kind: RelationKind,
) -> [Vec<(&'static str, Option<String>)>; 2] {
    let engine = target.engine;
    let mut reads = vec![(
        crate::i18n::t("sidebar.copy_name"),
        Some(relation.to_string()),
    )];
    if target.copies_relation_ddl(kind) {
        reads.push((crate::i18n::t("sidebar.copy_ddl"), None));
    }
    if let Some(sql) = select_top_sql(engine, schema, relation) {
        reads.push((crate::i18n::t("explorer.copy_select_top_100"), Some(sql)));
    }
    let mut writes = Vec::new();
    if let Some(sql) = drop_sql(engine, schema, relation, kind) {
        writes.push((crate::i18n::t("explorer.copy_drop"), Some(sql)));
    }
    if matches!(kind, RelationKind::Table | RelationKind::PartitionedTable) {
        writes.push((
            crate::i18n::t("explorer.copy_truncate"),
            Some(truncate_sql(engine, schema, relation)),
        ));
    }
    [reads, writes]
}

/// The command a preview's row opens with, as a result of its own
/// ([`Engine::opened_column`]), read off the row's cells by column name: a
/// Redis key's first `rows` entries, by the read its type takes. `None` where
/// rows open nothing, and for a type with no read.
pub fn open_row_sql<'a>(
    engine: Engine,
    rows: usize,
    cell: impl Fn(&str) -> Option<&'a str>,
) -> Option<String> {
    match engine.syntax() {
        Syntax::Redis => redis_cmd::browse::read(cell("key")?, cell("type")?, rows),
        Syntax::Sql | Syntax::Mongo => None,
    }
}

/// Whether a row matches `filter`, for the reference arrow: a constant rather
/// than `*`, so no column's value is read or sent back to answer it.
pub fn probe_sql(engine: Engine, schema: &str, relation: &str, filter: &str) -> String {
    format!(
        "SELECT 1{} LIMIT 1",
        from_where(&engine.qualified(schema, relation), filter)
    )
}

/// The size of what `preview_sql` would page through, for the status bar's
/// Count. Never run unasked: on a large table it is a full scan.
pub fn count_sql(engine: Engine, schema: &str, relation: &str, filter: &str) -> String {
    match engine.syntax() {
        Syntax::Sql => sql_count(engine.spec(), schema, relation, filter),
        Syntax::Mongo => mql::browse::count_documents(relation, filter),
        Syntax::Redis => redis_cmd::browse::count(filter),
    }
}

pub(crate) fn sql_count(spec: &EngineSpec, schema: &str, relation: &str, filter: &str) -> String {
    format!(
        "SELECT {}{}",
        spec.sql.count_all.aggregate(),
        from_where(&spec.qualified(schema, relation), filter)
    )
}

/// The `WHERE` is emitted here rather than spliced in later: this is the one
/// place that knows where the clause goes. `sql::with_order_by` anchors on the
/// `limit` node, so the sort still lands after the filter without knowing a
/// filter exists.
fn from_where(qualified: &str, filter: &str) -> String {
    let mut sql = format!(" FROM {qualified}");
    let filter = filter.trim();
    if !filter.is_empty() {
        sql.push_str(&format!(" WHERE {filter}"));
    }
    sql
}

#[cfg(test)]
mod tests {
    use crate::db::{Catalog, Relation, RelationKind, Routine, RoutineKind, Schema};

    use super::*;

    #[test]
    fn a_count_counts_what_the_preview_pages_through_and_passes_both_gates() {
        for (engine, aggregate) in [
            (Engine::Postgres, "COUNT(*)"),
            (Engine::MySql, "COUNT(*)"),
            (Engine::Sqlite, "COUNT(*)"),
            (Engine::Snowflake, "COUNT(*)"),
            // An `int` past 2^31 rows anywhere else.
            (Engine::SqlServer, "COUNT_BIG(*)"),
        ] {
            let all = count_sql(engine, "public", "orders", "");
            assert_eq!(
                all,
                format!(
                    "SELECT {aggregate} FROM {}",
                    engine.qualified("public", "orders")
                )
            );
            let narrowed = count_sql(engine, "public", "orders", " id > 3 ");
            assert!(narrowed.ends_with(" WHERE id > 3"));
            for sql in [&all, &narrowed] {
                assert!(crate::sql::is_generated_select(engine, sql), "{sql}");
                // Runnable in Read-only without a prompt: the Count button
                // refuses rather than asks.
                let verdict = crate::sql::classify(engine, sql);
                assert!(
                    crate::sql::gate(&verdict, crate::sql::Mode::ReadOnly, &[]).is_none(),
                    "{sql}"
                );
            }
        }

        let keys = count_sql(Engine::Redis, "db0", "keys", "");
        assert_eq!(keys, "DBSIZE");
        assert!(crate::sql::is_generated_select(Engine::Redis, &keys));
        let verdict = crate::sql::classify(Engine::Redis, &keys);
        assert!(crate::sql::gate(&verdict, crate::sql::Mode::ReadOnly, &[]).is_none());
        // `DBSIZE` counts every key, so a filtered count is refused, not wrong.
        let filtered = count_sql(Engine::Redis, "db0", "keys", "MATCH user:*");
        assert!(!crate::sql::is_generated_select(Engine::Redis, &filtered));
    }

    #[test]
    fn a_probe_passes_the_select_gate_and_pages_on_every_engine() {
        for engine in [
            Engine::Postgres,
            Engine::MySql,
            Engine::Sqlite,
            Engine::Snowflake,
            Engine::SqlServer,
        ] {
            let probe = probe_sql(engine, "public", "orders", "account_id = 7");
            assert!(crate::sql::is_generated_select(engine, &probe), "{probe}");
            let paged = crate::sql::paged(engine, &probe, &[]).expect("a probe has a limit");
            assert!(paged.starts_with("SELECT 1 FROM "), "{paged}");
        }
        assert!(
            crate::sql::paged(
                Engine::SqlServer,
                &probe_sql(Engine::SqlServer, "dbo", "orders", ""),
                &[]
            )
            .unwrap()
            .ends_with(" ORDER BY (SELECT NULL) OFFSET 0 ROWS FETCH NEXT 1 ROWS ONLY")
        );
    }

    #[test]
    fn a_row_keeps_its_id_when_the_catalog_around_it_moves() {
        let before = catalog();
        let mut after = catalog();
        after.schemas.insert(
            0,
            Schema {
                name: "aardvark".into(),
                relations: Vec::new(),
                routines: Vec::new(),
                sequences: Vec::new(),
            },
        );
        after.schemas[2].relations.insert(
            0,
            Relation {
                name: "a_new_table".into(),
                kind: RelationKind::Table,
                partition_of: None,
                size: None,
                rows: None,
                comment: None,
            },
        );

        fn ids(items: &[TreeItem], into: &mut HashSet<String>) {
            for item in items {
                into.insert(item.id.to_string());
                ids(&item.children, into);
            }
        }
        let (mut old, mut new) = (HashSet::new(), HashSet::new());
        ids(&tree(&before, "").items, &mut old);
        ids(&tree(&after, "").items, &mut new);
        assert!(old.is_subset(&new), "moved: {:?}", old.difference(&new));
    }

    #[test]
    fn a_tab_finds_its_row_by_kind_and_a_routine_by_its_arguments() {
        let catalog = catalog();
        let row = |name: &str, kind| object_row(&catalog, "public", name, kind);
        assert_eq!(
            row("accounts", ObjectKind::Relation(RelationKind::Table)).as_deref(),
            Some("relation-public\0accounts")
        );
        assert_eq!(
            row(
                "account_name(account_id bigint)",
                ObjectKind::Routine(RoutineKind::Function)
            )
            .as_deref(),
            Some("routine-Function-public\0account_name(account_id bigint)")
        );
        assert_eq!(
            row("account_name", ObjectKind::Routine(RoutineKind::Function)),
            None
        );
        assert_eq!(
            row("reindex()", ObjectKind::Relation(RelationKind::Table)),
            None
        );
    }

    fn catalog() -> Catalog {
        Catalog {
            schemas: vec![
                Schema {
                    name: "analytics".into(),
                    relations: vec![Relation {
                        name: "events".into(),
                        kind: RelationKind::Table,
                        partition_of: None,
                        size: None,
                        rows: None,
                        comment: None,
                    }],
                    routines: Vec::new(),
                    sequences: Vec::new(),
                },
                Schema {
                    name: "public".into(),
                    relations: vec![
                        Relation {
                            name: "active_accounts".into(),
                            kind: RelationKind::View,
                            partition_of: None,
                            size: None,
                            rows: None,
                            comment: None,
                        },
                        Relation {
                            name: "accounts".into(),
                            kind: RelationKind::Table,
                            partition_of: None,
                            size: None,
                            rows: None,
                            comment: None,
                        },
                    ],
                    routines: vec![
                        Routine {
                            name: "reindex".into(),
                            kind: RoutineKind::Procedure,
                            identity_arguments: String::new(),
                            result_type: String::new(),
                            language: "plpgsql".into(),
                            definition: String::new(),
                        },
                        Routine {
                            name: "account_name".into(),
                            kind: RoutineKind::Function,
                            identity_arguments: "account_id bigint".into(),
                            result_type: "text".into(),
                            language: "sql".into(),
                            definition: String::new(),
                        },
                    ],
                    sequences: Vec::new(),
                },
            ],
            database: None,
            ..Default::default()
        }
    }

    /// An unread schema is a folder holding one row that says it is loading,
    /// or why its read failed, ahead of the routines already read of it.
    #[test]
    fn an_unread_schema_holds_one_row_saying_it_is_loading_or_why_not() {
        let mut catalog = catalog();
        catalog.schemas[0].relations.clear();
        catalog.unread.insert("analytics".into(), None);
        let explorer = tree(&catalog, "");
        let analytics = &explorer.items[0];
        assert_eq!(analytics.children.len(), 1);
        assert_eq!(
            analytics.children[0].label.as_ref(),
            crate::sidebar::loading_label()
        );
        assert!(analytics.children[0].is_disabled());
        assert!(
            explorer.items[1]
                .children
                .iter()
                .all(|row| !row.is_disabled())
        );

        catalog
            .unread
            .insert("analytics".into(), Some("denied".into()));
        let explorer = tree(&catalog, "");
        assert_eq!(explorer.items[0].children[0].label.as_ref(), "denied");
    }

    fn partitioned_catalog() -> Catalog {
        let partition = |name: &str, parent: &str, kind| Relation {
            name: name.into(),
            kind,
            partition_of: Some(parent.into()),
            size: None,
            rows: None,
            comment: None,
        };

        Catalog {
            schemas: vec![Schema {
                name: "public".into(),
                relations: vec![
                    Relation {
                        name: "measurements".into(),
                        kind: RelationKind::PartitionedTable,
                        partition_of: None,
                        size: None,
                        rows: None,
                        comment: None,
                    },
                    partition("measurements_2025", "measurements", RelationKind::Table),
                    partition(
                        "measurements_2026",
                        "measurements",
                        RelationKind::PartitionedTable,
                    ),
                    partition(
                        "measurements_2026_q1",
                        "measurements_2026",
                        RelationKind::Table,
                    ),
                    Relation {
                        name: "accounts".into(),
                        kind: RelationKind::Table,
                        partition_of: None,
                        size: None,
                        rows: None,
                        comment: None,
                    },
                ],
                routines: Vec::new(),
                sequences: Vec::new(),
            }],
            database: None,
            ..Default::default()
        }
    }

    #[test]
    fn partitions_nest_under_their_parent_instead_of_their_category() {
        let explorer = tree(&partitioned_catalog(), "");
        let categories = &explorer.items[0].children;

        assert_eq!(
            categories
                .iter()
                .map(|c| c.label.as_ref())
                .collect::<Vec<_>>(),
            ["Tables", "Partitioned Tables"]
        );
        // The only table left in its own category is the one that is not a
        // partition of anything.
        assert_eq!(
            categories[0]
                .children
                .iter()
                .map(|c| c.label.as_ref())
                .collect::<Vec<_>>(),
            ["accounts"]
        );

        let parent = &categories[1].children[0];
        assert_eq!(parent.label, "measurements");
        assert_eq!(
            parent
                .children
                .iter()
                .map(|c| c.label.as_ref())
                .collect::<Vec<_>>(),
            ["measurements_2025", "measurements_2026"]
        );
        assert_eq!(parent.children[1].children[0].label, "measurements_2026_q1");

        // A nested row is still openable, and still points at the relation its
        // index names.
        assert_eq!(
            explorer
                .leaves
                .get(parent.children[1].children[0].id.as_ref()),
            Some(&ExplorerLeaf {
                target: ExplorerTarget::Relation {
                    schema_index: 0,
                    relation_index: 3,
                },
                kind: ObjectKind::Relation(RelationKind::Table),
                size: None,
            })
        );
    }

    #[test]
    fn a_catalog_without_partitions_nests_nothing() {
        let explorer = tree(&catalog(), "");

        for schema in &explorer.items {
            for category in &schema.children {
                for object in &category.children {
                    assert!(object.children.is_empty(), "{} nested", object.label);
                }
            }
        }
    }

    #[test]
    fn a_category_adds_up_the_sizes_its_objects_know_and_says_nothing_without_one() {
        let mut catalog = catalog();
        let sized = |name: &str, size| Relation {
            name: name.into(),
            kind: RelationKind::Table,
            partition_of: None,
            size,
            rows: None,
            comment: None,
        };
        let public = &mut catalog.schemas[1].relations;
        public[1].size = Some(1_000);
        public.push(sized("ledger", Some(24)));
        public.push(sized("audit", None));

        // `analytics` knows none of its sizes, and views and routines have none.
        let tables = "category-Tables-public".to_string();
        assert_eq!(
            tree(&catalog, "").category_sizes,
            HashMap::from([(tables.clone(), 1_024)])
        );
        // Of the rows the filter kept, as the category's count is.
        assert_eq!(
            tree(&catalog, "ledger").category_sizes,
            HashMap::from([(tables, 24)])
        );
        assert!(tree(&catalog, "audit").category_sizes.is_empty());
    }

    #[test]
    fn a_partitioned_tables_size_is_counted_once_not_again_for_its_partitions() {
        let mut catalog = partitioned_catalog();
        // As Postgres reports them: a partitioned table holds the sum of its
        // leaves, at every level.
        for (relation, size) in catalog.schemas[0].relations.iter_mut().zip([
            Some(300),
            Some(100),
            Some(200),
            Some(200),
            Some(50),
        ]) {
            relation.size = size;
        }

        assert_eq!(
            tree(&catalog, "").category_sizes,
            HashMap::from([
                ("category-Tables-public".to_string(), 50),
                ("category-Partitioned Tables-public".to_string(), 300),
            ])
        );
    }

    #[test]
    fn a_filter_matching_only_a_partition_totals_its_parents_full_size_once() {
        let mut catalog = partitioned_catalog();
        for (relation, size) in catalog.schemas[0].relations.iter_mut().zip([
            Some(300),
            Some(100),
            Some(200),
            Some(200),
            Some(50),
        ]) {
            relation.size = size;
        }

        assert_eq!(
            tree(&catalog, "2026_q1").category_sizes,
            HashMap::from([("category-Partitioned Tables-public".to_string(), 300)])
        );
    }

    #[test]
    fn a_filter_matching_a_partition_surfaces_it_under_its_parent() {
        let explorer = tree(&partitioned_catalog(), "2026_q1");
        let categories = &explorer.items[0].children;

        assert_eq!(categories.len(), 1);
        let parent = &categories[0].children[0];
        assert_eq!(parent.label, "measurements");
        assert_eq!(parent.children[0].label, "measurements_2026");
        assert_eq!(parent.children[0].children[0].label, "measurements_2026_q1");
    }

    #[test]
    fn filter_keeps_the_matching_object_hierarchy() {
        let explorer = tree(&catalog(), "account_name");
        let items = explorer.items;

        assert_eq!(items.len(), 1);
        assert_eq!(items[0].label, "public");
        assert_eq!(items[0].children.len(), 1);
        assert_eq!(items[0].children[0].label, "Functions");
        assert_eq!(
            items[0].children[0].children[0].label,
            "account_name(account_id bigint)"
        );
    }

    #[test]
    fn each_object_kind_gets_its_own_category() {
        let explorer = tree(&catalog(), "public");
        let categories = &explorer.items[0].children;

        assert_eq!(
            categories
                .iter()
                .map(|c| c.label.as_ref())
                .collect::<Vec<_>>(),
            ["Tables", "Views", "Functions", "Procedures"]
        );
        assert_eq!(categories[0].children[0].label, "accounts");
        assert_eq!(categories[1].children[0].label, "active_accounts");
        assert_eq!(categories[3].children[0].label, "reindex()");
    }

    #[test]
    fn matching_a_schema_keeps_all_of_its_objects() {
        let explorer = tree(&catalog(), "analytics");
        let items = explorer.items;

        assert_eq!(items.len(), 1);
        assert_eq!(items[0].label, "analytics");
        assert_eq!(items[0].children[0].children[0].label, "events");
    }

    #[test]
    fn repeated_paths_only_need_folders_when_a_different_path_shares_the_name() {
        let a = PathBuf::from("work/a/query.sql");
        let b = PathBuf::from("work/b/query.sql");
        assert_eq!(file_labels(&[a.clone(), a.clone()]), ["query.sql"; 2]);
        assert_eq!(
            file_labels(&[a.clone(), b, a]),
            ["query.sql — a", "query.sql — b", "query.sql — a"]
        );
    }

    #[test]
    fn a_listed_file_is_named_by_its_file_and_by_its_folder_too_where_names_meet() {
        let files_listed = [
            PathBuf::from("/work/reports/orders.sql"),
            PathBuf::from("/work/billing/orders.sql"),
            PathBuf::from("/work/daily.sql"),
        ];
        let listed = files(
            &files_listed,
            &["nightly".to_string()],
            "",
            FilesOrder::Added,
        );
        let rows: Vec<_> = listed.items[0]
            .children
            .iter()
            .map(|row| (row.id.as_ref(), row.label.as_ref()))
            .collect();
        assert_eq!(
            rows,
            [
                (r#"file:"/work/reports/orders.sql""#, "orders.sql — reports"),
                (r#"file:"/work/billing/orders.sql""#, "orders.sql — billing"),
                (r#"file:"/work/daily.sql""#, "daily.sql"),
                ("query:nightly", "nightly.sql"),
            ]
        );
        assert!(rows.iter().take(3).all(|(id, _)| is_file_row(id)));
        let chip =
            |open: &[&PathBuf]| file_label(&files_listed[0], open.iter().map(|p| p.as_path()));
        assert_eq!(chip(&[&files_listed[0], &files_listed[2]]), "orders.sql");
        assert_eq!(
            chip(&[&files_listed[0], &files_listed[1]]),
            "orders.sql — reports"
        );
        assert_eq!(listed.items[0].label.as_ref(), "Files");
        let narrowed = files(
            &files_listed,
            &["nightly".to_string()],
            "dai",
            FilesOrder::Added,
        );
        assert_eq!(narrowed.items[0].children.len(), 1);
    }

    #[test]
    fn the_files_group_lists_by_name_or_as_given_then_the_saved_queries() {
        let listed = [
            PathBuf::from("/work/zeta.sql"),
            PathBuf::from("/work/Beta.sql"),
        ];
        let queries = ["alpha".to_string(), "gamma".to_string()];
        let labels = |order| {
            files(&listed, &queries, "", order).items[0]
                .children
                .iter()
                .map(|row| row.label.to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            labels(FilesOrder::Name),
            ["alpha.sql", "Beta.sql", "gamma.sql", "zeta.sql"]
        );
        assert_eq!(
            labels(FilesOrder::Added),
            ["zeta.sql", "Beta.sql", "alpha.sql", "gamma.sql"]
        );
        assert_eq!(FilesOrder::from_slug(Some("added")), FilesOrder::Added);
        assert_eq!(FilesOrder::from_slug(Some("modified")), FilesOrder::Name);
    }

    #[cfg(unix)]
    #[test]
    fn files_whose_names_are_not_utf8_keep_rows_of_their_own() {
        use std::os::unix::ffi::OsStrExt;

        let path = |bytes: &[u8]| Path::new(std::ffi::OsStr::from_bytes(bytes)).to_path_buf();
        assert_ne!(
            file_row(&path(b"/work/q\x80.sql")),
            file_row(&path(b"/work/q\x81.sql"))
        );
    }

    #[test]
    fn every_saved_query_is_listed_under_its_group_and_a_filter_narrows_them() {
        let names = ["daily revenue".to_string(), "signups".to_string()];

        let all = files(&[], &names, "", FilesOrder::Name);
        assert_eq!(all.items.len(), 1);
        assert_eq!(all.items[0].id.as_ref(), FILES_GROUP);
        let rows: Vec<_> = all.items[0]
            .children
            .iter()
            .map(|row| (saved_query(&row.id), row.label.as_ref()))
            .collect();
        assert_eq!(
            rows,
            [
                (Some("daily revenue"), "daily revenue.sql"),
                (Some("signups"), "signups.sql")
            ]
        );

        let narrowed = files(&[], &names, "rev", FilesOrder::Name);
        assert_eq!(narrowed.items[0].children.len(), 1);
        assert_eq!(
            marked(&narrowed, "query:daily revenue", "daily revenue.sql").as_deref(),
            Some("rev")
        );

        // No query, or none the filter keeps, is no group rather than an
        // empty one.
        assert!(files(&[], &names, "zzz", FilesOrder::Name).items.is_empty());
        assert!(files(&[], &[], "", FilesOrder::Name).items.is_empty());
    }

    #[test]
    fn no_catalog_rows_id_reads_as_a_saved_query() {
        let explorer = tree(&catalog(), "");
        let mut ids = Vec::new();
        let mut stack: Vec<&TreeItem> = explorer.items.iter().collect();
        while let Some(item) = stack.pop() {
            ids.push(item.id.to_string());
            stack.extend(item.children.iter());
        }
        assert!(!ids.is_empty());
        assert!(
            ids.iter()
                .all(|id| saved_query(id).is_none() && id != FILES_GROUP)
        );
    }

    #[test]
    fn only_a_schemas_row_is_offered_as_the_active_schema() {
        // A schema named like the group is still a schema, and the group is
        // never one: picking it would set and save a schema called Queries.
        let names = ["daily".to_string()];
        let mut explorer = files(&[], &names, "", FilesOrder::Name);
        explorer.extend(tree(&catalog(), ""));
        let roots: Vec<_> = explorer
            .items
            .iter()
            .map(|item| (item.id.as_ref(), is_schema_row(&item.id)))
            .collect();
        assert_eq!(
            roots,
            [
                (FILES_GROUP, false),
                ("schema-analytics", true),
                ("schema-public", true)
            ]
        );
        let group = &explorer.items[0];
        assert!(!is_schema_row(&group.children[0].id));
        assert!(!is_schema_row(&explorer.items[1].children[0].id));
    }

    #[test]
    fn only_the_active_schema_opens_or_the_only_one_there_is() {
        // Each root of a sidebar built afresh, as `root_folds` leaves it. Built
        // expanded, so a schema it failed to close would show here as open.
        let shown = |catalog: &Catalog, saved: &BTreeMap<String, bool>, active| {
            let mut explorer = files(&[], &["daily".to_string()], "", FilesOrder::Name);
            explorer.extend(tree(catalog, ""));
            let folds = root_folds(&explorer.items, saved, active);
            with_folds(explorer.items, &folds)
                .iter()
                .map(|item| (item.id.to_string(), item.is_expanded()))
                .collect::<Vec<_>>()
        };
        let row = |id: &str, open| (id.to_string(), open);
        let none = BTreeMap::new();
        assert_eq!(
            shown(&catalog(), &none, Some("analytics")),
            [
                row(FILES_GROUP, true),
                row("schema-analytics", true),
                row("schema-public", false)
            ]
        );
        for active in [Some("gone"), None] {
            assert_eq!(
                shown(&catalog(), &none, active),
                [
                    row(FILES_GROUP, true),
                    row("schema-analytics", false),
                    row("schema-public", false)
                ],
                "two schemas, neither active"
            );
        }

        let saved = BTreeMap::from([
            ("schema-analytics".to_string(), false),
            ("schema-public".to_string(), true),
            (FILES_GROUP.to_string(), false),
            ("schema-dropped".to_string(), true),
        ]);
        assert_eq!(
            shown(&catalog(), &saved, Some("analytics")),
            [
                row(FILES_GROUP, false),
                row("schema-analytics", false),
                row("schema-public", true)
            ],
            "what the user left open or closed outranks the active schema"
        );

        let mut single = catalog();
        single.schemas.truncate(1);
        for within in [None, Some("gone")] {
            assert_eq!(
                shown(&single, &none, within),
                [row(FILES_GROUP, true), row("schema-analytics", true)],
                "the only schema, whatever names one not listed"
            );
        }
    }

    #[test]
    fn a_change_to_the_saved_queries_keeps_what_was_folded_and_opened() {
        let build = |names: &[String]| {
            let mut explorer = files(&[], names, "", FilesOrder::Name);
            explorer.extend(tree(&partitioned_catalog(), ""));
            explorer.items
        };
        let before = build(&["daily".to_string()]);
        let schema = before
            .iter()
            .find(|item| is_schema_row(&item.id))
            .expect("a schema row");
        let category = &schema.children[0];
        let parent = schema
            .children
            .iter()
            .flat_map(|category| &category.children)
            .find(|relation| relation.is_folder())
            .expect("a partitioned table");
        // The schema and a category folded, a partitioned table opened: the
        // opposite of how each is built. A clone shares its row's state, as
        // the tree's own entries do, so folding one folds the row.
        assert!(schema.is_expanded() && category.is_expanded() && !parent.is_expanded());
        let (schema_id, category_id, parent_id) = (
            schema.id.to_string(),
            category.id.to_string(),
            parent.id.to_string(),
        );
        let _ = schema.clone().expanded(false);
        let _ = category.clone().expanded(false);
        let _ = parent.clone().expanded(true);

        let after = with_folds(
            build(&["daily".to_string(), "signups".to_string()]),
            &folds(&before),
        );
        let state = folds(&after);
        assert_eq!(state.get(&schema_id), Some(&false));
        assert_eq!(state.get(&category_id), Some(&false));
        assert_eq!(state.get(&parent_id), Some(&true));
        // The group's new query is there, and the group is open as it was.
        assert_eq!(after[0].children.len(), 2);
        assert_eq!(state.get(FILES_GROUP), Some(&true));
    }

    fn marked(explorer: &ExplorerTree, id: &str, label: &str) -> Option<String> {
        let ranges = explorer.highlights.get(id)?;
        Some(ranges.iter().map(|range| &label[range.clone()]).collect())
    }

    #[test]
    fn a_subsequence_of_a_name_finds_it_and_marks_the_letters_it_matched() {
        let explorer = tree(&catalog(), "acct");
        let categories = &explorer.items[0].children;

        assert_eq!(explorer.items.len(), 1);
        assert_eq!(categories[0].children[0].label, "accounts");
        assert_eq!(
            marked(&explorer, "relation-public\0accounts", "accounts").as_deref(),
            Some("acct")
        );
        // A routine's row reads `name(args)`, and only the name was matched.
        let label = "account_name(account_id bigint)";
        assert_eq!(categories[2].children[0].label, label);
        assert_eq!(
            marked(
                &explorer,
                "routine-Function-public\0account_name(account_id bigint)",
                label
            )
            .as_deref(),
            Some("acct")
        );
        assert!(
            explorer.highlights["routine-Function-public\0account_name(account_id bigint)"]
                .iter()
                .all(|range| range.end <= "account_name".len())
        );
    }

    #[test]
    fn a_routine_signature_matches_as_a_substring_and_is_not_marked() {
        let by_argument = tree(&catalog(), "BIGINT");
        assert_eq!(
            by_argument.items[0].children[0].children[0].label,
            "account_name(account_id bigint)"
        );
        assert!(by_argument.highlights.is_empty());

        let by_language = tree(&catalog(), "plpgsql");
        assert_eq!(
            by_language.items[0].children[0].children[0].label,
            "reindex()"
        );

        // A subsequence of `account_id bigint`, which no name holds.
        assert!(tree(&catalog(), "acbt").items.is_empty());
    }

    #[test]
    fn only_a_row_whose_own_name_matched_is_marked() {
        let explorer = tree(&catalog(), "analytics");

        assert_eq!(
            marked(&explorer, "schema-analytics", "analytics").as_deref(),
            Some("analytics")
        );
        // Kept because its schema matched, not because of its name.
        assert!(explorer.leaves.contains_key("relation-analytics\0events"));
        assert!(
            !explorer
                .highlights
                .contains_key("relation-analytics\0events")
        );

        assert!(tree(&catalog(), "").highlights.is_empty());
    }

    #[test]
    fn tree_targets_use_catalog_indices_not_database_names() {
        let explorer = tree(&catalog(), "account_name");

        assert_eq!(
            explorer
                .leaves
                .get("routine-Function-public\0account_name(account_id bigint)"),
            Some(&ExplorerLeaf {
                target: ExplorerTarget::Routine {
                    schema_index: 1,
                    routine_index: 1,
                },
                kind: ObjectKind::Routine(RoutineKind::Function),
                size: None,
            })
        );
    }

    #[test]
    fn a_leaf_carries_the_kind_its_icon_is_drawn_from() {
        let explorer = tree(&catalog(), "public");
        let kind = |id: &str| explorer.leaves.get(id).map(|leaf| leaf.kind);

        // public: relation 0 is a view, relation 1 is a table.
        assert_eq!(
            kind("relation-public\0active_accounts"),
            Some(ObjectKind::Relation(RelationKind::View))
        );
        assert_eq!(
            kind("relation-public\0accounts"),
            Some(ObjectKind::Relation(RelationKind::Table))
        );
    }

    fn relation(schema: &str, name: &str) -> Member {
        Member::Object(ObjectRef {
            database: None,
            schema: schema.into(),
            name: name.into(),
            kind: ObjectKind::Relation(RelationKind::Table),
        })
    }

    fn folder(name: &str, members: Vec<Member>) -> Folder {
        Folder {
            name: name.into(),
            members,
        }
    }

    fn labels(items: &[TreeItem]) -> Vec<&str> {
        items.iter().map(|item| item.label.as_ref()).collect()
    }

    fn every_id(items: &[TreeItem], into: &mut Vec<String>) {
        for item in items {
            into.push(item.id.to_string());
            every_id(&item.children, into);
        }
    }

    #[test]
    fn query_pins_match_exact_names_even_when_the_library_is_out_of_order() {
        let shortcuts = Shortcuts {
            pins: vec![Pin::Member(query("daily")), Pin::Member(query("Daily"))],
            folders: vec![],
        };
        for names in [["daily", "weekly"], ["weekly", "daily"]] {
            let tree = super::shortcuts(
                &shortcuts,
                None,
                &names.map(String::from),
                &ShortcutDatabase::Unnamed,
                &Shown::everything(),
                "",
            );
            let rows = &tree.items[0].children;
            assert_eq!(tree.shortcuts[rows[0].id.as_ref()].query(), Some("daily"));
            assert_eq!(tree.shortcuts[rows[1].id.as_ref()].query(), None);
        }
    }

    #[test]
    fn a_folder_is_shortcuts_and_the_schemas_still_list_everything() {
        let shortcuts = Shortcuts {
            folders: vec![folder(
                "Hot",
                vec![
                    relation("public", "accounts"),
                    Member::Query("daily".into()),
                ],
            )],
            pins: Vec::new(),
        };
        let names = ["daily".to_string()];
        let mut explorer = super::shortcuts(
            &shortcuts,
            Some(&catalog()),
            &names,
            &ShortcutDatabase::Unnamed,
            &Shown::everything(),
            "",
        );
        explorer.extend(files(&[], &names, "", FilesOrder::Name));
        explorer.extend(tree(&catalog(), ""));

        assert_eq!(
            labels(&explorer.items),
            ["Hot", "Files", "analytics", "public"]
        );
        let hot = &explorer.items[0];
        assert_eq!(labels(&hot.children), ["accounts", "daily.sql"]);
        // The shortcut opens what the row it repeats opens.
        assert_eq!(
            explorer.leaves.get(hot.children[0].id.as_ref()),
            explorer.leaves.get("relation-public\0accounts")
        );
        assert!(explorer.leaves.contains_key("relation-public\0accounts"));
        assert_eq!(
            explorer.shortcuts[hot.children[1].id.as_ref()].query(),
            Some("daily")
        );
        assert_eq!(
            explorer.shortcuts[hot.id.as_ref()],
            Shortcut::Folder("Hot".into())
        );
    }

    #[test]
    fn a_shortcut_stands_for_the_row_of_what_it_repeats() {
        let catalog = catalog();
        let shortcuts = Shortcuts {
            folders: vec![folder(
                "Hot",
                vec![
                    relation("public", "accounts"),
                    Member::Query("daily".into()),
                ],
            )],
            pins: vec![Pin::Member(Member::Object(ObjectRef {
                database: None,
                schema: "public".into(),
                name: "account_name(account_id bigint)".into(),
                kind: ObjectKind::Routine(RoutineKind::Function),
            }))],
        };
        let names = ["daily".to_string()];
        let mut explorer = super::shortcuts(
            &shortcuts,
            Some(&catalog),
            &names,
            &ShortcutDatabase::Unnamed,
            &Shown::everything(),
            "",
        );
        explorer.extend(files(&[], &names, "", FilesOrder::Name));
        explorer.extend(tree(&catalog, ""));
        let mut ids = Vec::new();
        every_id(&explorer.items, &mut ids);

        let accounts = object_row(
            &catalog,
            "public",
            "accounts",
            ObjectKind::Relation(RelationKind::Table),
        )
        .expect("the table is listed");
        let function = object_row(
            &catalog,
            "public",
            "account_name(account_id bigint)",
            ObjectKind::Routine(RoutineKind::Function),
        )
        .expect("the function is listed");
        let daily = query_row("daily");
        for front in [&accounts, &function, &daily] {
            assert!(ids.contains(front), "{front:?} is a row of the tree");
        }

        let standing = |front: &str| -> Vec<&str> {
            ids.iter()
                .map(String::as_str)
                .filter(|id| stands_for(id, front, &explorer.shortcuts))
                .collect()
        };
        let hot = &explorer.items[1];
        let pinned = &explorer.items[0];
        assert_eq!(
            standing(&accounts),
            [hot.children[0].id.as_ref(), accounts.as_str()]
        );
        assert_eq!(
            standing(&daily),
            [hot.children[1].id.as_ref(), daily.as_str()]
        );
        assert_eq!(
            standing(&function),
            [pinned.children[0].id.as_ref(), function.as_str()]
        );
        assert!(!stands_for(hot.id.as_ref(), &accounts, &explorer.shortcuts));
    }

    #[test]
    fn pins_come_first_in_the_order_pinned_and_a_pinned_folder_moves_into_them() {
        let shortcuts = Shortcuts {
            folders: vec![
                folder("gamma", Vec::new()),
                folder("beta", vec![relation("analytics", "events")]),
                folder("Alpha", Vec::new()),
            ],
            pins: vec![
                Pin::Member(Member::Query("daily".into())),
                Pin::Folder("beta".into()),
                Pin::Member(relation("public", "accounts")),
            ],
        };
        let explorer = super::shortcuts(
            &shortcuts,
            Some(&catalog()),
            &["daily".into()],
            &ShortcutDatabase::Unnamed,
            &Shown::everything(),
            "",
        );

        assert_eq!(labels(&explorer.items), ["Pinned", "Alpha", "gamma"]);
        let pinned = &explorer.items[0];
        assert_eq!(labels(&pinned.children), ["daily.sql", "beta", "accounts"]);
        assert_eq!(labels(&pinned.children[1].children), ["events"]);
        // Nothing pinned is no group at all.
        let unpinned = Shortcuts {
            pins: Vec::new(),
            ..shortcuts
        };
        let explorer = super::shortcuts(
            &unpinned,
            Some(&catalog()),
            &[],
            &ShortcutDatabase::Unnamed,
            &Shown::everything(),
            "",
        );
        assert_eq!(labels(&explorer.items), ["Alpha", "beta", "gamma"]);
    }

    #[test]
    fn a_missing_member_stays_greyed_and_another_databases_is_left_out() {
        let elsewhere = |database: &str, name: &str| {
            Member::Object(ObjectRef {
                database: Some(database.into()),
                schema: "public".into(),
                name: name.into(),
                kind: ObjectKind::Relation(RelationKind::Table),
            })
        };
        let shortcuts = Shortcuts {
            folders: vec![folder(
                "Mixed",
                vec![
                    elsewhere("dev", "accounts"),
                    elsewhere("dev", "dropped"),
                    elsewhere("prod", "accounts"),
                    Member::Query("gone".into()),
                ],
            )],
            pins: Vec::new(),
        };
        let explorer = super::shortcuts(
            &shortcuts,
            Some(&catalog()),
            &[],
            &ShortcutDatabase::On("dev".into()),
            &Shown::everything(),
            "",
        );
        let rows = &explorer.items[0].children;

        assert_eq!(labels(rows), ["accounts", "dropped", "gone.sql"]);
        let missing: Vec<_> = rows
            .iter()
            .map(|row| match &explorer.shortcuts[row.id.as_ref()] {
                Shortcut::Member { missing, .. } => *missing,
                Shortcut::Folder(_) => panic!("a member is not a folder"),
            })
            .collect();
        assert_eq!(missing, [false, true, true]);
        assert!(!explorer.leaves.contains_key(rows[1].id.as_ref()));
        assert_eq!(explorer.shortcuts[rows[2].id.as_ref()].query(), None);
    }

    #[test]
    fn a_member_matches_only_in_the_database_it_names() {
        let object = |database: Option<&str>, schema: &str, name: &str| {
            Member::Object(ObjectRef {
                database: database.map(str::to_string),
                schema: schema.into(),
                name: name.into(),
                kind: ObjectKind::Relation(RelationKind::Table),
            })
        };
        let shortcuts = Shortcuts {
            folders: vec![folder(
                "Hot",
                vec![
                    object(Some("dev"), "public", "accounts"),
                    object(None, "analytics", "events"),
                ],
            )],
            pins: Vec::new(),
        };
        let listed = |database: ShortcutDatabase| {
            let explorer = super::shortcuts(
                &shortcuts,
                Some(&catalog()),
                &[],
                &database,
                &Shown::everything(),
                "",
            );
            explorer.items[0]
                .children
                .iter()
                .map(|row| match &explorer.shortcuts[row.id.as_ref()] {
                    Shortcut::Member { missing, .. } => (row.label.to_string(), *missing),
                    Shortcut::Folder(_) => panic!("a member is not a folder"),
                })
                .collect::<Vec<_>>()
        };

        // Without a database, a member cannot say which one it was made in.
        assert_eq!(
            listed(ShortcutDatabase::On("dev".into())),
            [("accounts".into(), false), ("events".into(), true)]
        );
        assert_eq!(
            listed(ShortcutDatabase::Unknown),
            [("events".to_string(), true)]
        );
    }

    #[test]
    fn members_differing_only_by_database_or_kind_are_rows_of_their_own() {
        let object = |database: Option<&str>, kind: RelationKind| {
            Member::Object(ObjectRef {
                database: database.map(str::to_string),
                schema: "public".into(),
                name: "accounts".into(),
                kind: ObjectKind::Relation(kind),
            })
        };
        let members = vec![
            object(Some("dev"), RelationKind::Table),
            object(None, RelationKind::Table),
            object(Some("dev"), RelationKind::View),
        ];
        let shortcuts = Shortcuts {
            folders: vec![folder("Hot", members.clone())],
            pins: Vec::new(),
        };
        let database = ShortcutDatabase::On("dev".into());
        let explorer = super::shortcuts(
            &shortcuts,
            Some(&catalog()),
            &[],
            &database,
            &Shown::everything(),
            "",
        );

        let listed: Vec<_> = explorer.items[0]
            .children
            .iter()
            .map(|row| match &explorer.shortcuts[row.id.as_ref()] {
                Shortcut::Member { member, .. } => member.clone(),
                Shortcut::Folder(_) => panic!("a member is not a folder"),
            })
            .collect();
        assert_eq!(listed, members);
    }

    #[test]
    fn a_pin_in_a_schema_the_filter_hides_is_hidden_not_missing() {
        let routine = Member::Object(ObjectRef {
            database: None,
            schema: "audit".into(),
            name: "purge()".into(),
            kind: ObjectKind::Routine(RoutineKind::Function),
        });
        let shortcuts = Shortcuts {
            folders: Vec::new(),
            pins: vec![
                Pin::Member(relation("audit", "events")),
                Pin::Member(routine),
                Pin::Member(relation("public", "dropped")),
            ],
        };
        let shown = crate::db::Include::from_stored(Vec::new(), vec!["public".into()]).resolve(
            crate::db::Levels::DatabaseThenSchema,
            None,
            None,
        );
        let mut narrowed = catalog();
        narrowed.schemas.retain(|schema| schema.name == "public");
        let explorer = super::shortcuts(
            &shortcuts,
            Some(&narrowed),
            &[],
            &ShortcutDatabase::Unnamed,
            &shown,
            "",
        );

        let states: Vec<_> = explorer.items[0]
            .children
            .iter()
            .map(|row| {
                let shortcut = &explorer.shortcuts[row.id.as_ref()];
                let Shortcut::Member {
                    missing, hidden, ..
                } = shortcut
                else {
                    panic!("a pinned object is a member shortcut");
                };
                (*missing, *hidden, shortcut.hidden_relation().is_some())
            })
            .collect();
        assert_eq!(
            states,
            [
                (false, true, true),
                (true, true, false),
                (true, false, false)
            ],
            "a hidden relation opens by name, a hidden routine cannot, a dropped one is missing"
        );
    }

    #[test]
    fn a_pin_on_a_relation_the_table_list_hides_is_hidden_not_missing() {
        let shortcuts = Shortcuts {
            folders: Vec::new(),
            pins: vec![
                // Hidden by the list, so absent from the narrowed catalog.
                Pin::Member(relation("public", "active_accounts")),
                // Shown by it and present.
                Pin::Member(relation("public", "accounts")),
                // In a schema with no list, present.
                Pin::Member(relation("analytics", "events")),
            ],
        };
        let shown = crate::db::Include::default()
            .with_tables(vec![crate::db::TableFilter {
                database: None,
                schema: "public".into(),
                tables: vec!["accounts".into()],
            }])
            .resolve(crate::db::Levels::Flat, None, None);
        let narrowed = shown.narrow_catalog(catalog());
        assert_eq!(narrowed.hidden_in("public"), 1);
        let explorer = super::shortcuts(
            &shortcuts,
            Some(&narrowed),
            &[],
            &ShortcutDatabase::Unnamed,
            &shown,
            "",
        );

        let states: Vec<_> = explorer.items[0]
            .children
            .iter()
            .map(|row| {
                let shortcut = &explorer.shortcuts[row.id.as_ref()];
                let Shortcut::Member {
                    missing, hidden, ..
                } = shortcut
                else {
                    panic!("a pinned object is a member shortcut");
                };
                (*missing, *hidden, shortcut.hidden_relation().is_some())
            })
            .collect();
        assert_eq!(
            states,
            [
                (false, true, true),
                (false, false, false),
                (false, false, false)
            ],
            "a hidden relation opens by name; the others are listed"
        );
    }

    #[test]
    fn the_tree_notes_how_many_relations_each_schema_row_lost_to_its_table_list() {
        let shown = crate::db::Include::default()
            .with_tables(vec![crate::db::TableFilter {
                database: None,
                schema: "public".into(),
                tables: vec!["accounts".into()],
            }])
            .resolve(crate::db::Levels::Flat, None, None);
        let built = tree(&shown.narrow_catalog(catalog()), "");
        assert_eq!(
            built.tables_left_out,
            HashMap::from([(schema_row("public"), 1)])
        );

        let mut both = tree(&catalog(), "");
        assert!(both.tables_left_out.is_empty());
        both.extend(built);
        assert_eq!(both.tables_left_out.len(), 1);
    }

    #[test]
    fn a_table_pinned_before_a_view_took_its_name_stays_missing() {
        let table = Member::Object(ObjectRef {
            database: None,
            schema: "public".into(),
            name: "active_accounts".into(),
            kind: ObjectKind::Relation(RelationKind::Table),
        });
        let shortcuts = Shortcuts {
            folders: Vec::new(),
            pins: vec![Pin::Member(table)],
        };
        let explorer = super::shortcuts(
            &shortcuts,
            Some(&catalog()),
            &[],
            &ShortcutDatabase::Unnamed,
            &Shown::everything(),
            "",
        );

        let row = &explorer.items[0].children[0];
        assert!(!explorer.leaves.contains_key(row.id.as_ref()));
        assert!(matches!(
            explorer.shortcuts[row.id.as_ref()],
            Shortcut::Member { missing: true, .. }
        ));
    }

    #[test]
    fn the_filter_reaches_into_folders_and_pins() {
        let shortcuts = Shortcuts {
            folders: vec![
                folder("Reports", vec![relation("public", "accounts")]),
                folder("Misc", vec![relation("analytics", "events")]),
                folder("Empty", Vec::new()),
            ],
            pins: vec![Pin::Member(relation("analytics", "events"))],
        };
        let build = |filter| {
            super::shortcuts(
                &shortcuts,
                Some(&catalog()),
                &[],
                &ShortcutDatabase::Unnamed,
                &Shown::everything(),
                filter,
            )
        };

        // With no filter an empty folder still shows.
        assert_eq!(
            labels(&build("").items),
            ["Pinned", "Empty", "Misc", "Reports"]
        );
        // A folder's name keeps all of its members.
        let by_folder = build("reports");
        assert_eq!(labels(&by_folder.items), ["Reports"]);
        assert_eq!(labels(&by_folder.items[0].children), ["accounts"]);
        // A member's name keeps it and its folder, and the group it is pinned in.
        let by_member = build("events");
        assert_eq!(labels(&by_member.items), ["Pinned", "Misc"]);
        assert_eq!(labels(&by_member.items[1].children), ["events"]);
        assert!(build("zzz").items.is_empty());
    }

    #[test]
    fn every_row_id_is_unique_whatever_a_folder_is_called() {
        let shortcuts = Shortcuts {
            folders: vec![
                folder(
                    "a",
                    vec![Member::Query("x".into()), relation("public", "accounts")],
                ),
                folder("a/query:x", vec![Member::Query("x".into())]),
                folder("pinned", vec![relation("public", "accounts")]),
                folder("queries", Vec::new()),
                folder("schema-public", Vec::new()),
            ],
            pins: vec![
                Pin::Member(Member::Query("x".into())),
                Pin::Member(relation("public", "accounts")),
                Pin::Folder("a".into()),
            ],
        };
        let names = ["x".to_string()];
        let mut explorer = super::shortcuts(
            &shortcuts,
            Some(&catalog()),
            &names,
            &ShortcutDatabase::Unnamed,
            &Shown::everything(),
            "",
        );
        explorer.extend(files(&[], &names, "", FilesOrder::Name));
        explorer.extend(tree(&catalog(), ""));

        let mut ids = Vec::new();
        every_id(&explorer.items, &mut ids);
        let unique: HashSet<_> = ids.iter().collect();
        assert_eq!(unique.len(), ids.len(), "{ids:?}");
        // A folder named like a schema is still no schema's row.
        assert!(
            explorer
                .shortcuts
                .keys()
                .all(|id| !is_schema_row(id) && saved_query(id).is_none())
        );
    }

    #[test]
    fn folders_follow_renames_and_refuse_a_name_taken_in_any_case() {
        let mut shortcuts = Shortcuts::default();
        shortcuts.add_folder("Reports").unwrap();
        assert_eq!(
            shortcuts.add_folder("reports"),
            Err("A folder named Reports already exists.".into())
        );
        assert!(shortcuts.add_folder("").is_err());
        assert_eq!(shortcuts.unused_name(), "New Folder");
        shortcuts.add_folder("New Folder").unwrap();
        assert_eq!(shortcuts.unused_name(), "New Folder 2");

        shortcuts.toggle("Reports", Member::Query("daily".into()));
        shortcuts.toggle("Reports", relation("public", "accounts"));
        shortcuts.toggle_pin(Pin::Folder("Reports".into()));
        shortcuts.toggle_pin(Pin::Member(Member::Query("daily".into())));
        // A rename to its own name in another case is no clash.
        shortcuts.rename_folder("Reports", "REPORTS").unwrap();
        assert!(shortcuts.rename_folder("REPORTS", "new folder").is_err());
        assert!(shortcuts.pinned(&Pin::Folder("REPORTS".into())));

        shortcuts.rename_query("daily", "nightly");
        assert!(shortcuts.holds("REPORTS", &Member::Query("nightly".into())));
        assert!(shortcuts.pinned(&Pin::Member(Member::Query("nightly".into()))));
        // A duplicate has no saved queries to point at.
        let copy = shortcuts.duplicated();
        assert_eq!(
            copy.folder("REPORTS").unwrap().members,
            [relation("public", "accounts")]
        );
        assert_eq!(copy.pins, [Pin::Folder("REPORTS".into())]);

        shortcuts.forget_query("nightly");
        assert!(!shortcuts.holds("REPORTS", &Member::Query("nightly".into())));
        assert_eq!(shortcuts.pins, [Pin::Folder("REPORTS".into())]);
        // A view of the name is another object, which toggles in beside it.
        let mut view = relation("public", "accounts");
        if let Member::Object(object) = &mut view {
            object.kind = ObjectKind::Relation(RelationKind::View);
        }
        shortcuts.toggle("REPORTS", view.clone());
        assert_eq!(
            shortcuts.folder("REPORTS").unwrap().members,
            [relation("public", "accounts"), view]
        );
        shortcuts.delete_folder("REPORTS");
        assert!(shortcuts.pins.is_empty());
    }

    #[test]
    fn an_object_kind_reads_back_from_its_slug() {
        for (kind, _) in RELATION_CATEGORIES {
            let kind = ObjectKind::Relation(kind);
            assert_eq!(ObjectKind::from_slug(kind.slug()), Some(kind));
        }
        for (kind, _) in ROUTINE_CATEGORIES {
            let kind = ObjectKind::Routine(kind);
            assert_eq!(ObjectKind::from_slug(kind.slug()), Some(kind));
        }
        assert_eq!(ObjectKind::from_slug("sequence-ish"), None);
    }

    #[test]
    fn the_sequence_kind_reads_back_from_its_slug() {
        assert_eq!(
            ObjectKind::from_slug("sequence"),
            Some(ObjectKind::Sequence)
        );
        assert_eq!(ObjectKind::Sequence.slug(), "sequence");
    }

    fn with_sequences(catalog: &mut Catalog, schema: &str, names: &[&str]) {
        let names = names.iter().map(|name| name.to_string()).collect();
        match catalog.schemas.iter_mut().find(|held| held.name == schema) {
            Some(held) => held.sequences = names,
            None => catalog.schemas.push(Schema {
                name: schema.into(),
                relations: Vec::new(),
                routines: Vec::new(),
                sequences: names,
            }),
        }
    }

    fn row_ids(items: &[TreeItem]) -> Vec<String> {
        let mut ids = Vec::new();
        let mut stack: Vec<&TreeItem> = items.iter().collect();
        while let Some(item) = stack.pop() {
            ids.push(item.id.to_string());
            stack.extend(&item.children);
        }
        ids.sort();
        ids
    }

    #[test]
    fn a_duckdb_sequence_reaches_a_sequences_category_of_its_own() {
        use crate::db::{CancelToken, Connection, ConnectionConfig, DUCKDB_IN_MEMORY, Fetch};
        let connection =
            Connection::open(ConnectionConfig::duckdb(DUCKDB_IN_MEMORY.to_string(), 0)).unwrap();
        connection
            .query(
                "CREATE TABLE t (id INTEGER); CREATE SEQUENCE s;",
                &CancelToken::default(),
                Fetch::default(),
            )
            .unwrap();
        let mut catalog = connection.catalog(&crate::db::Shown::everything()).unwrap();
        catalog.merge(
            connection
                .routines(&crate::db::Shown::everything())
                .unwrap(),
        );

        let tree = tree(&catalog, "");
        let ids = row_ids(&tree.items);
        assert!(
            ids.contains(&"category-Sequences-main".to_string()),
            "{ids:?}"
        );
        let id = "sequence-main\0s";
        assert!(ids.contains(&id.to_string()), "{ids:?}");
        let sequences = tree
            .items
            .iter()
            .flat_map(|schema| &schema.children)
            .find(|category| category.id == "category-Sequences-main")
            .expect("the category is in the schema");
        assert_eq!(
            sequences
                .children
                .iter()
                .map(|row| &*row.id)
                .collect::<Vec<_>>(),
            [id]
        );
        let leaf = tree.leaves[id];
        assert_eq!(leaf.kind, ObjectKind::Sequence);
        assert!(matches!(leaf.target, ExplorerTarget::Sequence { .. }));
        assert_eq!(leaf.size, None);
    }

    fn sequence(schema: &str, name: &str) -> Member {
        Member::Object(ObjectRef {
            database: None,
            schema: schema.into(),
            name: name.into(),
            kind: ObjectKind::Sequence,
        })
    }

    #[test]
    fn a_pinned_sequence_is_a_shortcut_to_its_row() {
        let mut held = catalog();
        with_sequences(&mut held, "public", &["s"]);
        let shortcuts = Shortcuts {
            folders: Vec::new(),
            pins: vec![Pin::Member(sequence("public", "s"))],
        };
        let built = |catalog: &Catalog| {
            super::shortcuts(
                &shortcuts,
                Some(catalog),
                &[],
                &ShortcutDatabase::Unnamed,
                &Shown::everything(),
                "",
            )
        };

        let pinned = built(&held);
        let row = &pinned.items[0].children[0];
        let Shortcut::Member { missing, .. } = &pinned.shortcuts[row.id.as_ref()] else {
            panic!("a pinned object is a member shortcut");
        };
        assert!(!missing);
        assert_eq!(
            pinned.shortcuts[row.id.as_ref()].repeats().as_deref(),
            Some("sequence-public\0s")
        );
        assert_eq!(pinned.leaves[row.id.as_ref()].kind, ObjectKind::Sequence);

        let gone = built(&catalog());
        let row = &gone.items[0].children[0];
        let Shortcut::Member { missing, .. } = &gone.shortcuts[row.id.as_ref()] else {
            panic!("a pinned object is a member shortcut");
        };
        assert!(missing);
        assert!(!gone.leaves.contains_key(row.id.as_ref()));
    }

    #[test]
    fn a_sequence_matches_the_filter_by_its_name() {
        let mut held = catalog();
        with_sequences(&mut held, "main", &["s"]);

        let found = tree(&held, "s");
        let ids = row_ids(&found.items);
        assert!(ids.contains(&"sequence-main\0s".to_string()), "{ids:?}");
        assert!(found.highlights.contains_key("sequence-main\0s"));

        let none = row_ids(&tree(&held, "zzz").items);
        assert!(
            none.iter().all(|id| !id.starts_with("category-Sequences-")),
            "{none:?}"
        );
    }

    #[test]
    fn a_schema_without_sequences_draws_exactly_as_before() {
        let ids = row_ids(&tree(&catalog(), "").items);
        assert!(ids.iter().all(|id| !id.contains("Sequences")), "{ids:?}");
        assert!(ids.iter().all(|id| !id.starts_with("sequence-")), "{ids:?}");
        let mut again = catalog();
        with_sequences(&mut again, "public", &[]);
        assert_eq!(row_ids(&tree(&again, "").items), ids);
    }

    #[test]
    fn a_flagged_target_with_no_sequence_shows_no_sequences_category_and_a_schema_of_only_sequences_is_listed()
     {
        // DuckDB lists sequences, and this schema of its has none.
        assert!(Target::built_in(Engine::DuckDb).abilities().lists_sequences);
        let ids = row_ids(&tree(&catalog(), "").items);
        assert!(ids.iter().all(|id| !id.starts_with("category-Sequences-")));

        let mut only = catalog();
        with_sequences(&mut only, "queues", &["jobs"]);
        let tree = tree(&only, "");
        let queues = tree
            .items
            .iter()
            .find(|schema| schema.id == "schema-queues")
            .expect("a schema of only sequences is listed");
        assert_eq!(
            queues
                .children
                .iter()
                .map(|row| &*row.id)
                .collect::<Vec<_>>(),
            ["category-Sequences-queues"]
        );
    }

    #[test]
    fn copied_statements_are_spelled_for_the_engine() {
        assert_eq!(
            select_top_sql(Engine::SqlServer, "dbo", "t").unwrap(),
            r#"SELECT TOP 100 * FROM "dbo"."t""#
        );
        assert_eq!(
            select_top_sql(Engine::MySql, "db", "t").unwrap(),
            "SELECT * FROM `db`.`t` LIMIT 100"
        );
        assert_eq!(
            drop_sql(Engine::Postgres, "public", "v", RelationKind::View).unwrap(),
            r#"DROP VIEW "public"."v";"#
        );
        assert_eq!(
            drop_sql(Engine::Snowflake, "S", "e", RelationKind::ForeignTable).unwrap(),
            r#"DROP EXTERNAL TABLE "S"."e";"#
        );
        assert_eq!(
            drop_sql(Engine::ClickHouse, "db", "d", RelationKind::Dictionary).unwrap(),
            "DROP DICTIONARY `db`.`d`;"
        );
        assert_eq!(
            truncate_sql(Engine::Sqlite, "main", "t"),
            r#"DELETE FROM "main"."t";"#
        );
        assert_eq!(
            drop_sql(Engine::MongoDb, "db", "c", RelationKind::Table).unwrap(),
            r#"db.getCollection("c").drop()"#
        );
        assert_eq!(
            truncate_sql(Engine::MongoDb, "db", "c"),
            r#"db.getCollection("c").deleteMany({})"#
        );
    }

    #[test]
    fn a_redis_row_opens_its_key_and_no_other_engines_row_opens_anything() {
        let row = |column: &str| match column {
            "key" => Some("queue:emails"),
            "type" => Some("list"),
            _ => None,
        };
        for engine in Engine::ALL {
            let opened = open_row_sql(engine, PREVIEW_ROW_LIMIT, row);
            assert_eq!(opened.is_some(), engine.opened_column().is_some());
        }
        assert_eq!(
            open_row_sql(Engine::Redis, PREVIEW_ROW_LIMIT, row).as_deref(),
            Some("LRANGE queue:emails 0 999")
        );
        let read = open_row_sql(Engine::Redis, PREVIEW_ROW_LIMIT, row).unwrap();
        let verdict = crate::sql::classify(Engine::Redis, &read);
        assert!(crate::sql::gate(&verdict, crate::sql::Mode::ReadOnly, &[]).is_none());
    }

    #[test]
    fn preview_sql_quotes_every_identifier_and_exposes_the_limit() {
        assert_eq!(
            preview_sql(
                Engine::Postgres,
                r#"odd"schema"#,
                r#"table"name"#,
                "",
                Some(PREVIEW_ROW_LIMIT),
                0
            ),
            r#"SELECT * FROM "odd""schema"."table""name" LIMIT 1000"#
        );
    }

    #[test]
    fn a_preview_with_no_limit_asks_for_every_row() {
        for engine in Engine::ALL {
            let sql = preview_sql(engine, "public", "accounts", "", None, 0);
            assert!(!sql.contains("LIMIT") && !sql.contains("limit("), "{sql}");
            assert!(crate::sql::is_generated_select(engine, &sql), "{sql}");
            assert_eq!(
                crate::sql::paged(engine, &sql, &["id".into()]).as_deref(),
                Some(sql.as_str()),
                "{engine:?}"
            );
        }
    }

    #[test]
    fn oracle_selects_its_top_rows_with_fetch_first() {
        assert_eq!(
            select_top_sql(Engine::Oracle, "HR", "EMPLOYEES").as_deref(),
            Some(r#"SELECT * FROM "HR"."EMPLOYEES" FETCH FIRST 100 ROWS ONLY"#)
        );
    }

    #[test]
    fn a_paged_preview_carries_its_offset_after_the_limit() {
        assert_eq!(
            preview_sql(
                Engine::Postgres,
                "public",
                "accounts",
                "",
                Some(1_000),
                2_000
            ),
            r#"SELECT * FROM "public"."accounts" LIMIT 1000 OFFSET 2000"#
        );
    }

    #[test]
    fn a_filter_lands_between_the_relation_and_the_limit() {
        // The one place the WHERE can go: after the FROM this function owns,
        // and ahead of the limit, so the filter picks the rows the page is cut
        // out of rather than being applied to a page already cut.
        assert_eq!(
            preview_sql(
                Engine::Postgres,
                "public",
                "accounts",
                r#""state" = 'ok'"#,
                Some(100),
                0
            ),
            r#"SELECT * FROM "public"."accounts" WHERE "state" = 'ok' LIMIT 100"#
        );
        assert_eq!(
            preview_sql(
                Engine::MySql,
                "dbdelve_dev",
                "accounts",
                "`state` = 'ok'",
                Some(100),
                200
            ),
            "SELECT * FROM `dbdelve_dev`.`accounts` WHERE `state` = 'ok' LIMIT 100 OFFSET 200"
        );
        assert_eq!(
            preview_sql(
                Engine::Sqlite,
                "main",
                "accounts",
                r#""state" = 'ok'"#,
                Some(1_000),
                0
            ),
            r#"SELECT * FROM "main"."accounts" WHERE "state" = 'ok' LIMIT 1000"#
        );
    }

    #[test]
    fn no_filter_generates_exactly_what_it_generated_before_there_were_filters() {
        // Byte-identical, per engine, with and without a page offset. Every
        // preview dbdelve has ever run is this statement, and a stray space or a
        // bare WHERE would change what the gate and `with_order_by` read back.
        for engine in [Engine::Postgres, Engine::MySql, Engine::Sqlite] {
            let qualified = engine.qualified("public", "accounts");
            assert_eq!(
                preview_sql(engine, "public", "accounts", "", Some(1_000), 0),
                format!("SELECT * FROM {qualified} LIMIT 1000")
            );
            assert_eq!(
                preview_sql(engine, "public", "accounts", "", Some(1_000), 2_000),
                format!("SELECT * FROM {qualified} LIMIT 1000 OFFSET 2000")
            );
            // Whitespace is not a filter: an input the user emptied by hand
            // must not write `WHERE   ` into the statement.
            assert_eq!(
                preview_sql(engine, "public", "accounts", "   ", Some(1_000), 0),
                format!("SELECT * FROM {qualified} LIMIT 1000")
            );
        }
    }

    fn query(name: &str) -> Member {
        Member::Query(name.into())
    }

    fn two_folders() -> Shortcuts {
        Shortcuts {
            folders: vec![
                folder("Hot", vec![query("a"), query("b"), query("c")]),
                folder("Cold", vec![query("d")]),
            ],
            pins: vec![Pin::Member(query("a")), Pin::Folder("Cold".into())],
        }
    }

    fn members(shortcuts: &Shortcuts, name: &str) -> Vec<Member> {
        shortcuts.folder(name).unwrap().members.clone()
    }

    #[test]
    fn a_drop_into_a_folder_moves_out_of_a_folder_and_adds_from_anywhere_else() {
        let hot = Container::Folder("Hot".into());
        let into_cold = Landing::Folder("Cold".into());

        let mut moved = two_folders();
        moved.drop_on(&Pin::Member(query("b")), Some(&hot), &into_cold);
        assert_eq!(members(&moved, "Hot"), [query("a"), query("c")]);
        assert_eq!(members(&moved, "Cold"), [query("d"), query("b")]);

        // From the schemas, Files or Pinned, the row stays where it was.
        for from in [None, Some(&Container::Pinned)] {
            let mut added = two_folders();
            added.drop_on(&Pin::Member(query("a")), from, &into_cold);
            assert_eq!(members(&added, "Hot"), [query("a"), query("b"), query("c")]);
            assert_eq!(members(&added, "Cold"), [query("d"), query("a")]);
            assert_eq!(added.pins, two_folders().pins);
        }
    }

    #[test]
    fn a_drop_never_lists_a_member_twice_and_into_its_own_folder_does_nothing() {
        let mut held = two_folders();
        held.drop_on(
            &Pin::Member(query("d")),
            None,
            &Landing::Folder("Cold".into()),
        );
        assert_eq!(held, two_folders());

        let hot = Container::Folder("Hot".into());
        held.drop_on(
            &Pin::Member(query("c")),
            Some(&hot),
            &Landing::Folder("Hot".into()),
        );
        assert_eq!(held, two_folders());

        // Moved into a folder that has it already: out of the one, still once
        // in the other.
        let mut moved = two_folders();
        moved.folders[1].members.push(query("a"));
        moved.drop_on(
            &Pin::Member(query("a")),
            Some(&hot),
            &Landing::Folder("Cold".into()),
        );
        assert_eq!(members(&moved, "Hot"), [query("b"), query("c")]);
        assert_eq!(members(&moved, "Cold"), [query("d"), query("a")]);

        let mut pinned = two_folders();
        pinned.drop_on(&Pin::Member(query("a")), Some(&hot), &Landing::Pinned);
        pinned.drop_on(&Pin::Folder("Cold".into()), None, &Landing::Pinned);
        assert_eq!(pinned, two_folders());
        pinned.drop_on(&Pin::Folder("Hot".into()), None, &Landing::Pinned);
        assert_eq!(pinned.pins.last(), Some(&Pin::Folder("Hot".into())));
        // A folder holds no folders.
        let mut nested = two_folders();
        nested.drop_on(
            &Pin::Folder("Cold".into()),
            None,
            &Landing::Folder("Hot".into()),
        );
        assert_eq!(nested, two_folders());
    }

    #[test]
    fn a_drop_beside_a_row_lands_on_the_side_of_it_the_pointer_was() {
        let hot = Container::Folder("Hot".into());
        let beside = |row: &str, after: bool| Landing::Beside {
            container: hot.clone(),
            row: Pin::Member(query(row)),
            after,
        };
        let dropped = |dragged: &str, landing: Landing| {
            let mut shortcuts = two_folders();
            shortcuts.drop_on(&Pin::Member(query(dragged)), Some(&hot), &landing);
            members(&shortcuts, "Hot")
        };
        // Down the list: taking the row out first must not shift where it lands.
        assert_eq!(
            dropped("a", beside("b", true)),
            [query("b"), query("a"), query("c")]
        );
        assert_eq!(
            dropped("a", beside("c", false)),
            [query("b"), query("a"), query("c")]
        );
        assert_eq!(
            dropped("a", beside("c", true)),
            [query("b"), query("c"), query("a")]
        );
        // Up the list.
        assert_eq!(
            dropped("c", beside("a", false)),
            [query("c"), query("a"), query("b")]
        );
        assert_eq!(
            dropped("c", beside("b", true)),
            [query("a"), query("b"), query("c")]
        );
        // On itself.
        assert_eq!(
            dropped("b", beside("b", true)),
            [query("a"), query("b"), query("c")]
        );

        // From another folder it moves in at that place.
        let mut moved = two_folders();
        let cold = Container::Folder("Cold".into());
        moved.drop_on(&Pin::Member(query("d")), Some(&cold), &beside("b", false));
        assert_eq!(
            members(&moved, "Hot"),
            [query("a"), query("d"), query("b"), query("c")]
        );
        assert!(members(&moved, "Cold").is_empty());

        let mut pins = two_folders();
        pins.drop_on(
            &Pin::Folder("Cold".into()),
            Some(&Container::Pinned),
            &Landing::Beside {
                container: Container::Pinned,
                row: Pin::Member(query("a")),
                after: false,
            },
        );
        assert_eq!(
            pins.pins,
            [Pin::Folder("Cold".into()), Pin::Member(query("a"))]
        );
        // A row that has since gone takes nothing out of where it came from.
        let mut stale = two_folders();
        stale.drop_on(
            &Pin::Member(query("d")),
            Some(&cold),
            &beside("gone", false),
        );
        assert_eq!(stale, two_folders());
    }

    #[test]
    fn a_rows_landing_follows_what_it_stands_for() {
        let explorer = super::shortcuts(
            &two_folders(),
            None,
            &["a".into(), "b".into(), "c".into(), "d".into()],
            &ShortcutDatabase::Unnamed,
            &Shown::everything(),
            "",
        );
        let hot = folder_row("Hot");
        let pinned_cold = nested_row(PINNED_GROUP, &folder_row("Cold"));
        let pinned_a = nested_row(PINNED_GROUP, &query("a").id());
        let hot_c = nested_row(&hot, &query("c").id());
        let land = |id: &str, dragged: Pin| landing(id, explorer.shortcuts.get(id), &dragged, true);
        let member = Pin::Member(query("b"));
        let folder = Pin::Folder("Hot".into());

        assert_eq!(land(PINNED_GROUP, folder.clone()), Some(Landing::Pinned));
        assert_eq!(
            land(&hot, member.clone()),
            Some(Landing::Folder("Hot".into()))
        );
        assert_eq!(land(&hot, folder.clone()), None);
        // Pinned, a folder is a pin among pins to another folder.
        assert_eq!(
            land(&pinned_cold, member.clone()),
            Some(Landing::Folder("Cold".into()))
        );
        assert_eq!(
            land(&pinned_cold, folder.clone()),
            Some(Landing::Beside {
                container: Container::Pinned,
                row: Pin::Folder("Cold".into()),
                after: true,
            })
        );
        assert_eq!(
            land(&pinned_a, folder.clone()),
            Some(Landing::Beside {
                container: Container::Pinned,
                row: Pin::Member(query("a")),
                after: true,
            })
        );
        assert_eq!(
            land(&hot_c, member),
            Some(Landing::Beside {
                container: Container::Folder("Hot".into()),
                row: Pin::Member(query("c")),
                after: true,
            })
        );
        assert_eq!(land(&hot_c, folder), None);
    }

    #[test]
    fn extending_a_tree_carries_what_the_filter_left_out() {
        let narrowed = Catalog {
            left_out: 3,
            ..catalog()
        };
        let built = super::tree(&narrowed, "");
        assert_eq!(built.left_out, 3);

        let mut after_queries = super::files(&[], &["q".to_string()], "", FilesOrder::Name);
        after_queries.extend(built);
        assert_eq!(after_queries.left_out, 3);

        let mut after_shortcuts = super::shortcuts(
            &Shortcuts::default(),
            Some(&narrowed),
            &[],
            &ShortcutDatabase::On("dev".into()),
            &Shown::everything(),
            "",
        );
        after_shortcuts.extend(super::tree(&narrowed, ""));
        assert_eq!(after_shortcuts.left_out, 3);
    }

    #[test]
    fn copy_name_is_the_first_thing_a_relation_menu_copies() {
        for name in ["birds", "b\"ü rds"] {
            let [reads, _] = relation_copies(
                Target::built_in(Engine::Postgres),
                "public",
                name,
                RelationKind::Table,
            );
            assert_eq!(
                reads[0],
                ("Copy Name", Some(name.to_string())),
                "the name as the catalog lists it, unquoted"
            );
        }
    }
}
