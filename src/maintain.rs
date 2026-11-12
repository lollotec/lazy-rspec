//! Store upkeep: merging stores from other machines or jobs, pruning records
//! that are no longer useful, and counting what is there.

use crate::record::{decode_set, TraceRecord};
use crate::run::{entries_hash, trace_hash, MAX_TRACES_TRIED};
use crate::state::hex;
use crate::store::Store;
use std::collections::HashSet;
use std::io;
use std::time::{Duration, SystemTime};

/// An unreferenced prelude set younger than this is left alone: a run in
/// progress may be about to store the first trace that refers to it.
const SET_GRACE: Duration = Duration::from_secs(24 * 3600);

#[derive(Default, Debug, PartialEq)]
pub struct MergeReport {
    pub added: usize,
    pub already_present: usize,
    /// Records that failed to decode or whose contents do not match their key.
    pub rejected: usize,
}

/// Copy every record `src` has and `dst` lacks. Records are immutable and
/// content-addressed, so this is a set union and can be repeated or run from
/// several sources in any order.
pub fn merge(dst: &dyn Store, src: &dyn Store) -> io::Result<MergeReport> {
    let mut report = MergeReport::default();
    // Sets first, so no copied trace ever refers to a set that is missing.
    for item in src.list("sets")? {
        let Some(bytes) = src.get(&item.key)? else { continue };
        let name = item.key.rsplit('/').next().unwrap_or("");
        let valid = decode_set(&bytes).is_some_and(|entries| hex(&entries_hash(&entries)) == name);
        copy(dst, &item.key, &bytes, valid, &mut report)?;
    }
    for spec in src.list("traces")? {
        for item in src.list(&spec.key)? {
            let Some(bytes) = src.get(&item.key)? else { continue };
            let name = item.key.rsplit('/').next().unwrap_or("");
            let valid = TraceRecord::decode(&bytes)
                .is_some_and(|r| hex(&trace_hash(&r.prelude, &r.entries)) == name);
            copy(dst, &item.key, &bytes, valid, &mut report)?;
        }
    }
    Ok(report)
}

fn copy(dst: &dyn Store, key: &str, bytes: &[u8], valid: bool, report: &mut MergeReport) -> io::Result<()> {
    if !valid {
        report.rejected += 1;
    } else if dst.put_if_absent(key, bytes)? {
        report.added += 1;
    } else {
        report.already_present += 1;
    }
    Ok(())
}

#[derive(Default, Debug, PartialEq)]
pub struct PruneReport {
    pub traces_removed: usize,
    pub traces_kept: usize,
    pub sets_removed: usize,
    pub sets_kept: usize,
}

/// Remove traces not used within `max_age`, traces beyond the newest few per
/// spec file (lookups never reach them), and prelude sets nothing refers to.
pub fn prune(store: &dyn Store, max_age: Duration, now: SystemTime) -> io::Result<PruneReport> {
    let mut report = PruneReport::default();
    let mut referenced: HashSet<String> = HashSet::new();
    let age = |used: Option<SystemTime>| used.and_then(|t| now.duration_since(t).ok()).unwrap_or_default();

    for spec in store.list("traces")? {
        for (i, item) in store.list(&spec.key)?.into_iter().enumerate() {
            let record = if i < MAX_TRACES_TRIED && age(item.used) <= max_age {
                store.get(&item.key)?.and_then(|b| TraceRecord::decode(&b))
            } else {
                None
            };
            match record {
                Some(record) => {
                    referenced.insert(format!("sets/{}", hex(&record.prelude)));
                    report.traces_kept += 1;
                }
                None => {
                    store.delete(&item.key)?;
                    report.traces_removed += 1;
                }
            }
        }
    }
    for item in store.list("sets")? {
        if referenced.contains(&item.key) || age(item.used) <= SET_GRACE {
            report.sets_kept += 1;
        } else {
            store.delete(&item.key)?;
            report.sets_removed += 1;
        }
    }
    Ok(report)
}

#[derive(Default, Debug, PartialEq)]
pub struct StoreStats {
    pub spec_keys: usize,
    pub traces: usize,
    pub sets: usize,
}

pub fn stats(store: &dyn Store) -> io::Result<StoreStats> {
    let mut stats = StoreStats { sets: store.list("sets")?.len(), ..Default::default() };
    for spec in store.list("traces")? {
        stats.spec_keys += 1;
        stats.traces += store.list(&spec.key)?.len();
    }
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::{encode_set, Entry};
    use crate::state::{Kind, State};
    use crate::store::FsStore;
    use std::path::PathBuf;

    const DAY: Duration = Duration::from_secs(24 * 3600);

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lazy-rspec-maintain-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn entry(path: &str, byte: u8) -> Entry {
        Entry { path: path.as_bytes().to_vec(), state: State { kind: Kind::File, digest: [byte; 32] } }
    }

    /// Store a prelude set and one trace that refers to it. Returns their keys.
    fn add(store: &dyn Store, spec: &str, byte: u8) -> (String, String) {
        let prelude = vec![entry("spec/spec_helper.rb", byte)];
        let set_key = format!("sets/{}", hex(&entries_hash(&prelude)));
        store.put_if_absent(&set_key, &encode_set(&prelude)).unwrap();
        let record = TraceRecord {
            prelude: entries_hash(&prelude),
            label: spec.as_bytes().to_vec(),
            created: 0,
            entries: vec![entry(spec, byte)],
            result: vec![byte],
        };
        let key = format!("traces/{spec}/{}", hex(&trace_hash(&record.prelude, &record.entries)));
        store.put_if_absent(&key, &record.encode()).unwrap();
        (set_key, key)
    }

    #[test]
    fn merging_is_a_union_and_rejects_damaged_records() {
        let (a, b) = (FsStore::new(&temp("merge-a")), FsStore::new(&temp("merge-b")));
        let (set_a, trace_a) = add(&a, "one", 1);
        add(&b, "one", 1);
        let (_, trace_b) = add(&b, "two", 2);
        b.put_if_absent("traces/two/not-a-trace", b"junk").unwrap();
        b.put_if_absent("sets/0000", &encode_set(&[entry("x", 9)])).unwrap();

        let report = merge(&a, &b).unwrap();
        assert_eq!(report, MergeReport { added: 2, already_present: 2, rejected: 2 });
        assert!(a.get(&trace_b).unwrap().is_some());
        assert!(a.get(&trace_a).unwrap().is_some() && a.get(&set_a).unwrap().is_some());
        assert_eq!(merge(&a, &b).unwrap().added, 0, "merging again adds nothing");
        assert_eq!(stats(&a).unwrap(), StoreStats { spec_keys: 2, traces: 2, sets: 2 });
    }

    #[test]
    fn pruning_removes_unused_traces_and_then_their_sets() {
        let store = FsStore::new(&temp("prune"));
        let (set, trace) = add(&store, "one", 1);
        let now = SystemTime::now();

        let kept = prune(&store, 30 * DAY, now + 29 * DAY).unwrap();
        assert_eq!(kept, PruneReport { traces_kept: 1, sets_kept: 1, ..Default::default() });

        let gone = prune(&store, 30 * DAY, now + 31 * DAY).unwrap();
        assert_eq!(gone, PruneReport { traces_removed: 1, sets_removed: 1, ..Default::default() });
        assert!(store.get(&trace).unwrap().is_none() && store.get(&set).unwrap().is_none());
    }

    #[test]
    fn pruning_spares_a_young_set_nothing_refers_to_yet() {
        let store = FsStore::new(&temp("grace"));
        let (set, trace) = add(&store, "one", 1);
        store.delete(&trace).unwrap();
        let now = SystemTime::now();
        assert_eq!(prune(&store, 30 * DAY, now).unwrap().sets_kept, 1);
        assert!(store.get(&set).unwrap().is_some());
        assert_eq!(prune(&store, 30 * DAY, now + 2 * DAY).unwrap().sets_removed, 1);
    }

    #[test]
    fn pruning_keeps_only_the_newest_traces_per_spec() {
        let store = FsStore::new(&temp("cap"));
        for byte in 0..(MAX_TRACES_TRIED as u8 + 3) {
            add(&store, "one", byte);
        }
        let report = prune(&store, 30 * DAY, SystemTime::now()).unwrap();
        assert_eq!((report.traces_kept, report.traces_removed), (MAX_TRACES_TRIED, 3));
    }
}
