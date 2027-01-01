//! A provisional list for the explorer while the server answers. Only names
//! and kinds cross the disk boundary, never comments or routine definitions.

use super::{grids_directory, write_file_with};
use crate::db::{Catalog, ConnectionConfig, Relation, RelationKind, Schema, Shown};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{Read, Write},
    path::PathBuf,
    sync::Weak,
};

const MAX_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Clone)]
pub(crate) struct Cache {
    path: PathBuf,
    key: String,
}

#[derive(Serialize, Deserialize)]
struct Listing<S = String> {
    key: S,
    left_out: usize,
    schemas: Vec<ListedSchema<S>>,
}

#[derive(Serialize, Deserialize)]
struct ListedSchema<S> {
    name: S,
    relations: Vec<(S, RelationKind, Option<S>)>,
}

impl Cache {
    pub(crate) fn new(
        id: &str,
        config: &ConnectionConfig,
        shown: &Shown,
        startup: &str,
    ) -> Option<Self> {
        // A service can change the endpoint and login behind an unchanged name.
        if config.service().is_some() {
            return None;
        }
        let scope = serde_json::to_vec(&(config.snapshot_key(), shown, startup)).ok()?;
        // One file per profile, removed with its grids but outside grid pruning.
        Some(Self {
            path: grids_directory(id).ok()?.join("relations-v1.cache"),
            key: hex::encode(ring::digest::digest(&ring::digest::SHA256, &scope)),
        })
    }

    pub(crate) fn read(&self) -> Option<Catalog> {
        let mut bytes = Vec::new();
        fs::File::open(&self.path)
            .ok()?
            .take(MAX_BYTES + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        if bytes.len() as u64 > MAX_BYTES {
            return None;
        }
        let saved: Listing = serde_json::from_slice(&bytes).ok()?;
        if saved.key != self.key || saved.schemas.is_empty() {
            return None;
        }
        let schemas = saved
            .schemas
            .into_iter()
            .map(|schema| Schema {
                name: schema.name,
                relations: schema
                    .relations
                    .into_iter()
                    .map(|(name, kind, partition_of)| Relation {
                        name,
                        kind,
                        partition_of,
                        size: None,
                        rows: None,
                        comment: None,
                    })
                    .collect(),
                routines: Vec::new(),
                sequences: Vec::new(),
            })
            .collect();
        Some(Catalog {
            schemas,
            left_out: saved.left_out,
            ..Catalog::default()
        })
    }

    fn encode(&self, catalog: &Catalog) -> Option<Vec<u8>> {
        // A lazy schema needs a live reader on expand. Never turn it into
        // an apparently empty schema or start a second load from a snapshot.
        if !catalog.unread.is_empty() || catalog.schemas.is_empty() {
            return None;
        }
        let saved = Listing {
            key: self.key.as_str(),
            left_out: catalog.left_out,
            schemas: catalog
                .schemas
                .iter()
                .map(|schema| ListedSchema {
                    name: schema.name.as_str(),
                    relations: schema
                        .relations
                        .iter()
                        .map(|relation| {
                            (
                                relation.name.as_str(),
                                relation.kind,
                                relation.partition_of.as_deref(),
                            )
                        })
                        .collect(),
                })
                .collect(),
        };
        serde_json::to_vec(&saved)
            .ok()
            .filter(|bytes| bytes.len() as u64 <= MAX_BYTES)
    }

    pub(crate) fn write(
        &self,
        catalog: &Catalog,
        current: &Weak<()>,
        lock_owner: impl FnOnce() -> Option<fs::File>,
    ) {
        if current.strong_count() == 0 {
            return;
        }
        // Serialize and stage outside the profiles lock. Under that lock,
        // check both the saved owner (another window can remove it) and
        // whether a newer live read in this window has superseded this one.
        let lock_current = || lock_owner().filter(|_| current.strong_count() != 0);
        let Some(bytes) = self.encode(catalog) else {
            // An old, smaller list must not reappear on every restart.
            if let Some(_held) = lock_current() {
                let _ = fs::remove_file(&self.path);
            }
            return;
        };
        let _ = write_file_with(
            &self.path,
            |file| file.write_all(&bytes),
            |from, to| {
                let Some(_held) = lock_current() else {
                    return fs::remove_file(from);
                };
                fs::rename(from, to)
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{Include, Levels, ServerConfig};

    #[test]
    fn only_the_same_login_database_script_and_filter_reuse_names() {
        crate::store::tests::with_home(|| {
            let config = ConnectionConfig::SqlServer(ServerConfig {
                host: "server".into(),
                user: "reader".into(),
                password: "secret".into(),
                ..ServerConfig::default()
            });
            let shown = |database: &str, include: Include| {
                include.resolve(Levels::DatabaseThenSchema, Some(database), None)
            };
            let all = shown("shop", Include::default());
            let cache = Cache::new("dev", &config, &all, "SET language English").unwrap();
            assert!(cache.read().is_none());
            let catalog = Catalog {
                schemas: vec![Schema {
                    name: "dbo".into(),
                    relations: vec![Relation {
                        name: "orders".into(),
                        kind: RelationKind::Table,
                        partition_of: None,
                        size: None,
                        rows: None,
                        comment: Some("private".into()),
                    }],
                    routines: Vec::new(),
                    sequences: Vec::new(),
                }],
                ..Catalog::default()
            };
            let owner = std::sync::Arc::new(());
            let current = std::sync::Arc::downgrade(&owner);
            let lock = || crate::store::lock_profiles().ok();
            cache.write(&catalog, &current, lock);
            crate::store::prune_grids("dev", &Default::default());
            let read = |config: &ConnectionConfig, shown: &Shown, script: &str| {
                Cache::new("dev", config, shown, script).unwrap().read()
            };
            let cached = read(&config, &all, "SET language English").unwrap();
            let relation = &cached.schemas[0].relations[0];
            assert_eq!(relation.name, "orders");
            assert_eq!(relation.comment, None);
            let saved = fs::read_to_string(&cache.path).unwrap();
            for withheld in [
                "private",
                "secret",
                "SET language English",
                "server",
                "reader",
            ] {
                assert!(!saved.contains(withheld));
            }
            let other = ConnectionConfig::SqlServer(ServerConfig {
                user: "other".into(),
                ..config.server().unwrap().clone()
            });
            assert!(read(&other, &all, "SET language English").is_none());
            assert!(read(&config, &all, "").is_none());
            for changed in [
                shown("elsewhere", Include::default()),
                shown("shop", Include::from_stored(vec![], vec!["sales".into()])),
            ] {
                assert!(read(&config, &changed, "SET language English").is_none());
            }
            fs::write(&cache.path, "{").unwrap();
            assert!(cache.read().is_none());
            cache.write(&catalog, &current, lock);
            let mut lazy = catalog.clone();
            lazy.unread.insert("elsewhere".into(), None);
            cache.write(&lazy, &current, lock);
            assert!(cache.read().is_none());
            cache.write(&catalog, &current, lock);
            let mut large = catalog.clone();
            large.schemas[0].relations[0].name = "x".repeat(MAX_BYTES as usize);
            cache.write(&large, &current, lock);
            assert!(cache.read().is_none());
            cache.write(&catalog, &current, lock);
            crate::store::delete_grids("dev").unwrap();
            // A window that still owns a token has lost the saved profile.
            cache.write(&catalog, &current, || None);
            assert!(cache.read().is_none());
            drop(owner);
            cache.write(&catalog, &current, lock);
            assert!(cache.read().is_none());
        });
    }
}
