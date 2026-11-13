//! The cache side of `lazy-rspec run`: answer the runner's plan request from
//! stored traces, and store a new trace for every spec file that passes.
//!
//! The runner talks to the supervisor through files in a private run
//! directory and marker probes. Because the runner is blocked in the marker's
//! syscall until the supervisor has handled it, each exchange is a plain
//! synchronous call:
//!
//! - `plan`: the runner has written `plan-request`; the supervisor writes
//!   `plan-response` saying which spec files can be skipped, and puts each
//!   skipped file's cached result where the runner can read it.
//! - `end/<label>`: the runner has written `result`; the supervisor pairs it
//!   with the scope's inputs and stores a trace.

use crate::record::{decode_set, encode_set, Entry, TraceRecord};
use crate::state::{hex, set_hash, state_of, Access, Kind, State};
use crate::store::Store;
use crate::tracer::{Ctx, ScopeReport, Sink, Stats};
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

/// Bump when the meaning of a stored trace changes.
const KEY_VERSION: &[u8] = b"lazy-rspec key 1\0";
/// How many stored traces to try per spec file before giving up.
pub const MAX_TRACES_TRIED: usize = 16;

#[derive(Default, Debug)]
pub struct Summary {
    pub planned: bool,
    pub files: usize,
    pub hits: usize,
    pub ran: usize,
    pub stored: usize,
    /// Passing runs not stored because an input changed while they ran.
    pub unstable: usize,
    /// One of the inputs that changed, to help find the cause.
    pub unstable_example: Option<String>,
    /// Why nothing is being cached this run, if so.
    pub uncacheable: Option<String>,
}

pub struct RunSink<'s> {
    store: &'s dyn Store,
    run_dir: PathBuf,
    /// Inputs that are not traced per path: name and value pairs.
    global_inputs: Vec<(String, Vec<u8>)>,
    global_key: [u8; 32],
    cacheable: bool,
    prelude: Option<Prelude>,
    path_memo: HashMap<(Vec<u8>, Access), State>,
    set_memo: HashMap<[u8; 32], bool>,
    touched_sets: HashSet<[u8; 32]>,
    set_ages: Option<HashMap<String, Option<SystemTime>>>,
    /// The plan request already answered, if any.
    planned_request: Option<Vec<u8>>,
    pub summary: Summary,
}

struct Prelude {
    hash: [u8; 32],
    entries: Vec<Entry>,
    /// A prelude input that changed while the suite booted, if any.
    unstable: Option<Vec<u8>>,
    stored: bool,
}

impl<'s> RunSink<'s> {
    pub fn new(store: &'s dyn Store, run_dir: PathBuf, global_inputs: Vec<(String, Vec<u8>)>) -> Self {
        RunSink {
            store,
            run_dir,
            global_inputs,
            global_key: [0; 32],
            cacheable: false,
            prelude: None,
            path_memo: HashMap::new(),
            set_memo: HashMap::new(),
            touched_sets: HashSet::new(),
            set_ages: None,
            planned_request: None,
            summary: Summary::default(),
        }
    }

    fn plan(&mut self, ctx: &mut Ctx) -> io::Result<()> {
        let request = std::fs::read(self.run_dir.join("plan-request"))?;
        // The marker is repeated if a signal interrupted the runner's probe.
        // The answer already written still stands.
        if self.planned_request.as_deref() == Some(&request[..]) {
            return Ok(());
        }
        let mut hasher = blake3::Hasher::new();
        hasher.update(KEY_VERSION);
        for (name, value) in &self.global_inputs {
            feed(&mut hasher, name.as_bytes());
            feed(&mut hasher, value);
        }
        let mut files: Vec<Vec<u8>> = Vec::new();
        let mut cacheable = true;
        for line in request.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
            let (kind, value) = match line.iter().position(|&b| b == b'\t') {
                Some(i) => (&line[..i], &line[i + 1..]),
                None => (line, &b""[..]),
            };
            match kind {
                b"file" => files.push(value.to_vec()),
                b"uncacheable" => {
                    cacheable = false;
                    self.summary.uncacheable = Some(String::from_utf8_lossy(value).into_owned());
                }
                // Anything else describes the runner's environment.
                _ => feed(&mut hasher, line),
            }
        }
        self.global_key = *hasher.finalize().as_bytes();
        self.cacheable = cacheable;
        self.summary.planned = true;
        self.summary.files = files.len();

        // Answer what the store already can. Only for the rest is a store
        // that mirrors a remote one asked to catch up, in one batch, and
        // only those are then looked up again.
        let mut hits: Vec<Option<Vec<u8>>> = Vec::with_capacity(files.len());
        for label in &files {
            hits.push(if cacheable && trackable(label) { self.lookup(ctx, label)? } else { None });
        }
        if cacheable {
            let missed: Vec<usize> =
                (0..files.len()).filter(|&i| hits[i].is_none() && trackable(&files[i])).collect();
            let prefixes: Vec<String> =
                missed.iter().map(|&i| format!("traces/{}", self.spec_key(&files[i]))).collect();
            if !prefixes.is_empty() && self.store.prefetch(&prefixes) {
                // A prelude set that was missing may have arrived too.
                self.set_memo.retain(|_, matched| *matched);
                for i in missed {
                    hits[i] = self.lookup(ctx, &files[i])?;
                }
            }
        }

        let mut response = Vec::new();
        for (i, hit) in hits.into_iter().enumerate() {
            match hit {
                Some(result) => {
                    let path = self.run_dir.join(format!("cached-{i}"));
                    std::fs::write(&path, result)?;
                    response.extend_from_slice(b"hit\t");
                    response.extend_from_slice(path.as_os_str().as_encoded_bytes());
                    self.summary.hits += 1;
                }
                None => response.extend_from_slice(b"miss"),
            }
            response.push(b'\n');
        }
        std::fs::write(self.run_dir.join("plan-response"), response)?;
        self.planned_request = Some(request);
        Ok(())
    }

    fn spec_key(&self, label: &[u8]) -> String {
        let mut hasher = blake3::Hasher::new();
        hasher.update(&self.global_key);
        hasher.update(label);
        hex(hasher.finalize().as_bytes())
    }

    /// The cached result of the newest stored trace that still describes the
    /// current tree.
    fn lookup(&mut self, ctx: &mut Ctx, label: &[u8]) -> io::Result<Option<Vec<u8>>> {
        let prefix = format!("traces/{}", self.spec_key(label));
        for item in self.store.list(&prefix)?.into_iter().take(MAX_TRACES_TRIED) {
            let key = item.key;
            let Some(record) = self.store.get(&key)?.and_then(|b| TraceRecord::decode(&b)) else {
                continue;
            };
            if record.label == label
                && self.set_matches(ctx, &record.prelude)?
                && self.entries_match(ctx, &record.entries)
            {
                // Mark both records as in use so pruning and expiry keep
                // them, at most once a day each.
                if stale(item.used) {
                    let _ = self.store.touch(&key);
                }
                if self.touched_sets.insert(record.prelude) {
                    let set_key = format!("sets/{}", hex(&record.prelude));
                    if stale(self.set_last_used(&set_key)) {
                        let _ = self.store.touch(&set_key);
                    }
                }
                return Ok(Some(record.result));
            }
        }
        Ok(None)
    }

    /// When a prelude set was last used, from one listing kept for the run.
    fn set_last_used(&mut self, key: &str) -> Option<SystemTime> {
        let store = self.store;
        let ages = self.set_ages.get_or_insert_with(|| {
            store.list("sets").unwrap_or_default().into_iter().map(|l| (l.key, l.used)).collect()
        });
        ages.get(key).copied().flatten()
    }

    fn set_matches(&mut self, ctx: &mut Ctx, hash: &[u8; 32]) -> io::Result<bool> {
        if let Some(&known) = self.set_memo.get(hash) {
            return Ok(known);
        }
        let entries = self.store.get(&format!("sets/{}", hex(hash)))?.and_then(|b| decode_set(&b));
        let matches = match entries {
            Some(entries) => self.entries_match(ctx, &entries),
            None => false,
        };
        self.set_memo.insert(*hash, matches);
        Ok(matches)
    }

    fn entries_match(&mut self, ctx: &mut Ctx, entries: &[Entry]) -> bool {
        entries.iter().all(|e| {
            // A path that could not be read then proves nothing now.
            if e.state.kind == Kind::Error {
                return false;
            }
            let access = e.state.kind.access();
            let now = *self
                .path_memo
                .entry((e.path.clone(), access))
                .or_insert_with(|| state_of(ctx.policy, ctx.cache, &e.path, access));
            now == e.state
        })
    }

    fn take_result(&self, label: &[u8]) -> Option<(bool, Vec<u8>)> {
        let path = self.run_dir.join("result");
        let bytes = std::fs::read(&path).ok()?;
        let _ = std::fs::remove_file(&path);
        let mut parts = bytes.splitn(3, |&b| b == b'\n');
        let status = parts.next()?;
        let for_label = parts.next()?;
        let blob = parts.next()?;
        (for_label == label).then(|| (status == b"passed", blob.to_vec()))
    }

    fn store_trace(&mut self, label: Vec<u8>, entries: Vec<Entry>, result: Vec<u8>) -> io::Result<()> {
        let spec_key = self.spec_key(&label);
        let Some(prelude) = self.prelude.as_mut() else {
            return Ok(());
        };
        if !prelude.stored {
            let key = format!("sets/{}", hex(&prelude.hash));
            self.store.put_if_absent(&key, &encode_set(&prelude.entries))?;
            prelude.stored = true;
        }
        let key = format!("traces/{spec_key}/{}", hex(&trace_hash(&prelude.hash, &entries)));
        let created = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let record = TraceRecord { prelude: prelude.hash, label, created, entries, result };
        self.store.put_if_absent(&key, &record.encode())?;
        self.summary.stored += 1;
        Ok(())
    }
}

impl Sink for RunSink<'_> {
    fn mark(&mut self, ctx: &mut Ctx, name: &[u8], _stats: &Stats) -> io::Result<()> {
        if name == b"plan" {
            self.plan(ctx)?;
        }
        Ok(())
    }

    fn scope_closed(&mut self, _ctx: &mut Ctx, report: ScopeReport, stats: &Stats) -> io::Result<()> {
        let entries: Vec<Entry> =
            report.inputs.iter().map(|i| Entry { path: i.path.clone(), state: i.state }).collect();
        if report.label.is_empty() {
            let pairs: Vec<_> = entries.iter().map(|e| (e.path.clone(), e.state)).collect();
            self.prelude = Some(Prelude {
                hash: set_hash(&pairs),
                entries,
                unstable: report.unstable.first().cloned(),
                stored: false,
            });
            return Ok(());
        }
        self.summary.ran += 1;
        let Some((passed, result)) = self.take_result(&report.label) else {
            return Ok(());
        };
        if !passed || !self.cacheable || !trackable(&report.label) {
            return Ok(());
        }
        // An incomplete or shifting trace could justify a wrong skip later.
        if stats.unreadable > 0 {
            return Ok(());
        }
        let prelude_unstable = self.prelude.as_ref().and_then(|p| p.unstable.clone());
        if let Some(path) = report.unstable.first().cloned().or(prelude_unstable) {
            self.summary.unstable += 1;
            self.summary.unstable_example.get_or_insert_with(|| String::from_utf8_lossy(&path).into_owned());
            return Ok(());
        }
        self.store_trace(report.label, entries, result)
    }
}

pub fn entries_hash(entries: &[Entry]) -> [u8; 32] {
    let pairs: Vec<_> = entries.iter().map(|e| (e.path.clone(), e.state)).collect();
    set_hash(&pairs)
}

/// The name a trace is stored under within its spec key.
pub fn trace_hash(prelude: &[u8; 32], entries: &[Entry]) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(prelude);
    hasher.update(&entries_hash(entries));
    *hasher.finalize().as_bytes()
}

/// A record last marked as used this long ago is marked again when it is
/// used, which bounds the marking to once a day per record.
const MARK_USED_AFTER: Duration = Duration::from_secs(24 * 3600);

fn stale(used: Option<SystemTime>) -> bool {
    match used {
        Some(used) => SystemTime::now().duration_since(used).is_ok_and(|age| age >= MARK_USED_AFTER),
        None => true,
    }
}

/// Only spec files inside the project have their own contents traced.
fn trackable(label: &[u8]) -> bool {
    !label.is_empty() && label[0] != b'/'
}

fn feed(hasher: &mut blake3::Hasher, bytes: &[u8]) {
    hasher.update(&(bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}
