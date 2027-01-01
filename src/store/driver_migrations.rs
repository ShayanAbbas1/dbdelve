//! One upgrade per extracted engine and data directory. A failed download
//! only follows the original saved profiles. A profile created or imported
//! later must never turn into permission to fetch an executable at startup.

use std::collections::{BTreeMap, BTreeSet};
use std::{fs, io};

use serde::{Deserialize, Serialize};

use super::{dbdelve_directory, lock_profiles, write_file};

#[derive(Clone, PartialEq, Serialize, Deserialize)]
enum Migration {
    Pending(BTreeSet<String>),
    Complete,
    Removed,
}

type Ledger = BTreeMap<String, Migration>;
pub(crate) type Candidates = BTreeMap<&'static str, BTreeSet<String>>;

#[derive(Default)]
pub(crate) struct Plan {
    pub(crate) pending: Candidates,
    pub(crate) removed: BTreeSet<&'static str>,
}

// Keep the record out of profiles.toml. Share its lock only for a small
// read/modify/write, never for a download or while waiting on the UI.
fn edit<T>(change: impl FnOnce(&mut Ledger) -> T) -> Result<T, String> {
    let _held = lock_profiles()?;
    let path = dbdelve_directory()?.join("driver-migrations.json");
    let mut ledger: Ledger = match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| error.to_string())?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ledger::new(),
        Err(error) => return Err(error.to_string()),
    };
    let before = ledger.clone();
    let result = change(&mut ledger);
    if before != ledger {
        write_file(
            &path,
            &serde_json::to_string(&ledger).map_err(|error| error.to_string())?,
        )?;
    }
    Ok(result)
}

pub(crate) fn plan(candidates: Candidates) -> Result<Plan, String> {
    edit(|ledger| {
        let mut plan = Plan::default();
        for (id, saved) in candidates {
            let entry = ledger
                .entry(id.into())
                .or_insert_with(|| Migration::Pending(saved.clone()));
            match entry {
                Migration::Pending(prior) => {
                    prior.retain(|profile| saved.contains(profile));
                    if prior.is_empty() {
                        *entry = Migration::Complete;
                    } else {
                        plan.pending.insert(id, prior.clone());
                    }
                }
                Migration::Removed => {
                    plan.removed.insert(id);
                }
                Migration::Complete => {}
            }
        }
        plan
    })
}

pub(crate) fn removed(id: &str) -> Result<bool, String> {
    edit(|ledger| matches!(ledger.get(id), Some(Migration::Removed)))
}

// Other windows may receive the same plan. Hold a separate lock across
// the download so a second window observes its result before retrying.
pub(crate) fn ensure_pending(
    id: &str,
    ensure: fn(&str) -> Result<(), String>,
) -> Result<(), String> {
    let path = dbdelve_directory()?.join(format!("driver-migration-{id}.lock"));
    let held = fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .map_err(|error| error.to_string())?;
    held.lock().map_err(|error| error.to_string())?;
    if edit(|ledger| matches!(ledger.get(id), Some(Migration::Pending(_))))? {
        ensure(id)?;
        edit(|ledger| {
            if let Some(state @ Migration::Pending(_)) = ledger.get_mut(id) {
                *state = Migration::Complete;
            }
        })?;
    }
    Ok(())
}

pub(crate) fn finish(id: &str, removed: bool) -> Result<(), String> {
    edit(|ledger| {
        ledger.insert(
            id.into(),
            if removed {
                Migration::Removed
            } else {
                Migration::Complete
            },
        );
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::with_home;

    #[test]
    fn driver_setup_only_retries_original_profiles_and_handles_later_extractions() {
        with_home(|| {
            let mut saved = Candidates::from([
                ("redis", BTreeSet::from(["cache".into()])),
                ("turso", BTreeSet::new()),
            ]);
            assert_eq!(plan(saved.clone()).unwrap().pending.len(), 1);
            saved.get_mut("turso").unwrap().insert("later".into());
            saved.get_mut("redis").unwrap().insert("import".into());
            let retry = plan(saved.clone()).unwrap();
            assert_eq!(retry.pending.len(), 1);
            assert_eq!(retry.pending["redis"], BTreeSet::from(["cache".to_owned()]));
            saved.get_mut("redis").unwrap().remove("cache");
            assert!(plan(saved.clone()).unwrap().pending.is_empty());
            saved.insert("mongo", BTreeSet::from(["documents".into()]));
            assert!(plan(saved.clone()).unwrap().pending.contains_key("mongo"));
            finish("mongo", false).unwrap();
            assert!(plan(saved.clone()).unwrap().pending.is_empty());
            finish("mongo", true).unwrap();
            let next = plan(saved).unwrap();
            assert!(next.pending.is_empty());
            assert!(next.removed.contains("mongo"));
            assert!(removed("mongo").unwrap());
            finish("mongo", false).unwrap();
            assert!(!removed("mongo").unwrap());
        });
    }

    #[test]
    fn driver_setup_skips_a_completed_or_removed_driver_from_another_window() {
        with_home(|| {
            let saved = Candidates::from([
                ("redis", BTreeSet::from(["cache".into()])),
                ("turso", BTreeSet::from(["local".into()])),
            ]);
            let first = plan(saved.clone()).unwrap();
            let second = plan(saved.clone()).unwrap();
            assert_eq!(first.pending, second.pending);
            ensure_pending("redis", |id| {
                assert_eq!(id, "redis");
                Ok(())
            })
            .unwrap();
            finish("turso", true).unwrap();
            for id in second.pending.keys() {
                ensure_pending(id, |_| panic!("stale plan started a download")).unwrap();
            }
            assert!(plan(saved).unwrap().pending.is_empty());
        });
    }

    #[test]
    fn driver_setup_does_not_repeat_an_upgrade_when_the_record_is_damaged() {
        with_home(|| {
            let path = dbdelve_directory().unwrap().join("driver-migrations.json");
            write_file(&path, "{").unwrap();
            assert!(
                plan(Candidates::from([(
                    "redis",
                    BTreeSet::from(["cache".into()])
                )]))
                .is_err()
            );
            assert_eq!(fs::read_to_string(path).unwrap(), "{");
        });
    }
}
