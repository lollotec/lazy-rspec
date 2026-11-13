//! A local store kept in step with a remote one.
//!
//! Talking to a remote store for every lookup would cost a round trip or
//! more per spec file, one after another. Instead a run works against the
//! local store and reaches for the remote one only when it has to:
//!
//! 1. **After local lookups.** For the spec files the local store could not
//!    answer, list the remote traces and download those it lacks, over
//!    several connections at once. A run the local store answers in full
//!    makes no remote request here.
//! 2. **During lookups.** A prelude set that is missing locally is fetched
//!    when a trace first refers to it.
//! 3. **At the end.** Upload the records this run stored, and refresh the
//!    age of remote records it used, so expiry rules keep them.
//!
//! Downloaded records keep the time they were last used remotely, so the
//! once-a-day rule for marking a record as used works across machines.
//!
//! The remote store is an optimisation. If it cannot be reached the run
//! carries on with the local store alone and says so once.

use crate::store::{Listed, Store};
use std::collections::HashSet;
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::UNIX_EPOCH;

pub const WORKERS: usize = 16;

#[derive(Default, Debug, Clone, PartialEq)]
pub struct SyncReport {
    pub fetched: usize,
    pub pushed: usize,
    pub refreshed: usize,
    /// The first failure talking to the remote store, if any.
    pub error: Option<String>,
}

#[derive(Default)]
struct State {
    to_push: Vec<String>,
    to_refresh: HashSet<String>,
    report: SyncReport,
    /// Set after a failure; the remote store is left alone from then on.
    offline: bool,
}

pub struct Synced<'a> {
    local: &'a (dyn Store + Sync),
    remote: &'a (dyn Store + Sync),
    state: Mutex<State>,
}

impl<'a> Synced<'a> {
    pub fn new(local: &'a (dyn Store + Sync), remote: &'a (dyn Store + Sync)) -> Self {
        Synced { local, remote, state: Mutex::new(State::default()) }
    }

    fn offline(&self) -> bool {
        self.state.lock().unwrap().offline
    }

    fn fail(&self, error: &io::Error) {
        let mut state = self.state.lock().unwrap();
        state.offline = true;
        state.report.error.get_or_insert_with(|| error.to_string());
    }

    /// Upload what this run stored and refresh what it used. Call once, when
    /// the run is over.
    pub fn finish(&self) -> SyncReport {
        let mut state = std::mem::take(&mut *self.state.lock().unwrap());
        if state.offline {
            return state.report;
        }
        let pushes = parallel(&state.to_push, |key| -> io::Result<bool> {
            match self.local.get(key)? {
                Some(bytes) => self.remote.put_if_absent(key, &bytes),
                None => Ok(false),
            }
        });
        let to_refresh: Vec<String> = state.to_refresh.into_iter().collect();
        let refreshes = parallel(&to_refresh, |key| self.remote.touch(key));

        for outcome in pushes {
            match outcome {
                Ok(true) => state.report.pushed += 1,
                Ok(false) => {}
                Err(e) => drop(state.report.error.get_or_insert_with(|| e.to_string())),
            }
        }
        for outcome in refreshes {
            match outcome {
                Ok(()) => state.report.refreshed += 1,
                Err(e) => drop(state.report.error.get_or_insert_with(|| e.to_string())),
            }
        }
        state.report
    }
}

impl Store for Synced<'_> {
    fn prefetch(&self, prefixes: &[String]) -> bool {
        if self.offline() {
            return false;
        }
        let listings = parallel(prefixes, |prefix| self.remote.list(prefix));
        let mut missing = Vec::new();
        for (prefix, listing) in prefixes.iter().zip(listings) {
            let remote = match listing {
                Ok(remote) => remote,
                Err(e) => {
                    self.fail(&e);
                    return false;
                }
            };
            let local: HashSet<String> =
                self.local.list(prefix).unwrap_or_default().into_iter().map(|l| l.key).collect();
            missing.extend(remote.into_iter().filter(|item| !local.contains(&item.key)));
        }
        let fetched = parallel(&missing, |item| -> io::Result<bool> {
            match self.remote.get(&item.key)? {
                Some(bytes) => self.local.put_copy(&item.key, &bytes, item.used),
                None => Ok(false),
            }
        });
        let mut arrived = false;
        for outcome in fetched {
            match outcome {
                Ok(true) => {
                    self.state.lock().unwrap().report.fetched += 1;
                    arrived = true;
                }
                Ok(false) => {}
                Err(e) => self.fail(&e),
            }
        }
        arrived
    }

    fn get(&self, key: &str) -> io::Result<Option<Vec<u8>>> {
        if let Some(bytes) = self.local.get(key)? {
            return Ok(Some(bytes));
        }
        if self.offline() {
            return Ok(None);
        }
        // On a worker thread, like every remote call, so the supervisor's
        // timer signal cannot interrupt the request.
        let key = key.to_string();
        match parallel(std::slice::from_ref(&key), |key| self.remote.get(key)).pop() {
            Some(Ok(Some(bytes))) => {
                // When it was last used remotely is not known here. Recording
                // the oldest possible time makes the first use refresh it.
                if self.local.put_copy(&key, &bytes, Some(UNIX_EPOCH))? {
                    self.state.lock().unwrap().report.fetched += 1;
                }
                Ok(Some(bytes))
            }
            Some(Ok(None)) | None => Ok(None),
            Some(Err(e)) => {
                self.fail(&e);
                Ok(None)
            }
        }
    }

    fn put_if_absent(&self, key: &str, bytes: &[u8]) -> io::Result<bool> {
        let written = self.local.put_if_absent(key, bytes)?;
        if written {
            self.state.lock().unwrap().to_push.push(key.to_string());
        }
        Ok(written)
    }

    fn list(&self, prefix: &str) -> io::Result<Vec<Listed>> {
        self.local.list(prefix)
    }

    /// Callers mark a record as used at most once a day, so each call is
    /// worth one remote request, unless the record is about to be uploaded.
    fn touch(&self, key: &str) -> io::Result<()> {
        let mut state = self.state.lock().unwrap();
        if !state.to_push.iter().any(|k| k == key) {
            state.to_refresh.insert(key.to_string());
        }
        drop(state);
        self.local.touch(key)
    }

    fn delete(&self, key: &str) -> io::Result<()> {
        self.local.delete(key)
    }
}

/// Apply `f` to every item on a small pool of threads, keeping the order.
fn parallel<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let next = AtomicUsize::new(0);
    let results: Mutex<Vec<Option<R>>> = Mutex::new((0..items.len()).map(|_| None).collect());
    std::thread::scope(|scope| {
        for _ in 0..WORKERS.min(items.len()) {
            scope.spawn(|| {
                block_signals();
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(item) = items.get(i) else { break };
                    let result = f(item);
                    results.lock().unwrap()[i] = Some(result);
                }
            });
        }
    });
    results.into_inner().unwrap().into_iter().map(|r| r.expect("every item was processed")).collect()
}

/// Keep the supervisor's signals, its interval timer above all, on the main
/// thread. A worker in the middle of a network call must not be interrupted.
pub(crate) fn block_signals() {
    // SAFETY: plain signal-mask calls on the current thread.
    unsafe {
        let mut all: libc::sigset_t = std::mem::zeroed();
        libc::sigfillset(&mut all);
        libc::pthread_sigmask(libc::SIG_BLOCK, &all, std::ptr::null_mut());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::FsStore;

    fn temp(name: &str) -> FsStore {
        let dir = std::env::temp_dir().join(format!("lazy-rspec-sync-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        FsStore::new(&dir)
    }

    #[test]
    fn parallel_keeps_order_and_handles_no_items() {
        let items: Vec<u32> = (0..100).collect();
        assert_eq!(parallel(&items, |n| n * 2), items.iter().map(|n| n * 2).collect::<Vec<_>>());
        assert!(parallel(&Vec::<u32>::new(), |n| *n).is_empty());
    }

    #[test]
    fn fetches_what_is_missing_and_pushes_what_is_new() {
        let (local, remote) = (temp("local"), temp("remote"));
        remote.put_if_absent("traces/k/shared", b"s").unwrap();
        remote.put_if_absent("traces/k/remote-only", b"r").unwrap();
        remote.put_if_absent("traces/other/unrelated", b"u").unwrap();
        remote.put_if_absent("sets/prelude", b"p").unwrap();
        local.put_if_absent("traces/k/shared", b"s").unwrap();

        let synced = Synced::new(&local, &remote);
        assert!(synced.prefetch(&["traces/k".to_string()]), "something new arrived");
        assert!(!synced.prefetch(&["traces/k".to_string()]), "nothing new the second time");
        assert_eq!(local.get("traces/k/remote-only").unwrap().as_deref(), Some(&b"r"[..]));
        assert_eq!(local.get("traces/other/unrelated").unwrap(), None, "only what was asked for");

        // A set is fetched the first time something reads it.
        assert_eq!(synced.get("sets/prelude").unwrap().as_deref(), Some(&b"p"[..]));
        assert_eq!(local.get("sets/prelude").unwrap().as_deref(), Some(&b"p"[..]));
        assert_eq!(synced.get("sets/nowhere").unwrap(), None);

        assert!(synced.put_if_absent("traces/k/new", b"n").unwrap());
        assert!(!synced.put_if_absent("traces/k/shared", b"x").unwrap());
        assert_eq!(remote.get("traces/k/new").unwrap(), None, "uploads wait for the end of the run");

        let report = synced.finish();
        assert_eq!(report, SyncReport { fetched: 2, pushed: 1, refreshed: 0, error: None });
        assert_eq!(remote.get("traces/k/new").unwrap().as_deref(), Some(&b"n"[..]));
    }

    #[test]
    fn downloads_keep_their_remote_age_and_touches_reach_the_remote_store() {
        let (local, remote) = (temp("touch-local"), temp("touch-remote"));
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3 * 24 * 3600);
        remote.put_copy("traces/k/old", b"x", Some(old)).unwrap();
        remote.put_copy("sets/prelude", b"p", Some(old)).unwrap();

        let synced = Synced::new(&local, &remote);
        synced.prefetch(&["traces/k".to_string()]);
        assert_eq!(local.list("traces/k").unwrap()[0].used, Some(old), "listed with its remote age");
        synced.get("sets/prelude").unwrap();
        assert_eq!(local.list("sets").unwrap()[0].used, Some(UNIX_EPOCH), "age unknown, so as old as can be");

        synced.put_if_absent("traces/k/new", b"n").unwrap();
        for key in ["traces/k/old", "sets/prelude", "traces/k/new"] {
            synced.touch(key).unwrap();
        }
        let report = synced.finish();
        assert_eq!((report.pushed, report.refreshed), (1, 2), "a record being uploaded needs no refresh");
        assert!(remote.list("traces/k").unwrap().iter().all(|l| l.used > Some(old)));
    }

    /// A remote store that is down.
    struct Unreachable;

    impl Store for Unreachable {
        fn put_if_absent(&self, _: &str, _: &[u8]) -> io::Result<bool> {
            Err(io::Error::other("unreachable"))
        }
        fn get(&self, _: &str) -> io::Result<Option<Vec<u8>>> {
            Err(io::Error::other("unreachable"))
        }
        fn list(&self, _: &str) -> io::Result<Vec<Listed>> {
            Err(io::Error::other("unreachable"))
        }
        fn touch(&self, _: &str) -> io::Result<()> {
            Err(io::Error::other("unreachable"))
        }
        fn delete(&self, _: &str) -> io::Result<()> {
            Err(io::Error::other("unreachable"))
        }
    }

    #[test]
    fn carries_on_locally_when_the_remote_store_is_down() {
        let local = temp("offline");
        local.put_if_absent("traces/k/a", b"a").unwrap();
        let remote = Unreachable;
        let synced = Synced::new(&local, &remote);

        synced.prefetch(&["traces/k".to_string()]);
        assert_eq!(synced.list("traces/k").unwrap().len(), 1);
        assert_eq!(synced.get("traces/k/a").unwrap().as_deref(), Some(&b"a"[..]));
        assert_eq!(synced.get("sets/missing").unwrap(), None);
        assert!(synced.put_if_absent("traces/k/b", b"b").unwrap());

        let report = synced.finish();
        assert_eq!((report.fetched, report.pushed), (0, 0));
        assert_eq!(report.error.as_deref(), Some("unreachable"));
    }
}
