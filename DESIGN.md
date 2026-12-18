# lazy-rspec design

lazy-rspec runs only the RSpec files whose inputs have changed. It observes
every file a spec file touches by tracing system calls, hashes those inputs,
and stores the result. On the next run, a spec file whose recorded inputs all
still hash the same is skipped.

Linux only. Requires kernel 5.19 or newer.

## Confirmed decisions

| Decision | Choice |
|---|---|
| Dependency observation | seccomp user-notify |
| Execution model | Boot once, fork one child per spec file |
| Languages | Rust binary for tracing, hashing and the cache; thin Ruby gem for RSpec integration |
| Cache | Append-only, mergeable, behind a backend interface |
| Backends | Filesystem and S3 (the interface must also fit DynamoDB) |
| In scope for v1 | Rails support, CI-shareable cache, S3 backend |
| Rails boot | Harness disables bootsnap and eager loading |
| Out of scope for v1 | Parallel workers, watch mode, DynamoDB backend, ptrace fallback |

## Background

Dependencies are only known after a spec has run, so a cache key cannot be
computed up front. This is the "verifying traces" model from *Build Systems à
la Carte*, also used by ccache's manifest mode and Bazel's discovered inputs:
store the observed inputs with their hashes, and treat a spec as up to date
when a stored trace still matches the current tree.

Ruby-level tracking (`Coverage`, `$LOADED_FEATURES`) is not sufficient. It
misses non-Ruby inputs such as YAML, ERB, fixtures and locale files, and it
misses load-time-only dependencies (for example a reference to `User::ROLES`
when another spec already loaded `user.rb`).

Failed lookups are dependencies too. A new file earlier in `$LOAD_PATH`
changes which file `require` resolves to. A stdlib-only Ruby boot measured
during research made 3,150 file syscalls, 776 of which returned `ENOENT`.

## Components

### Supervisor (Rust, `lazy-rspec` binary)

- Spawns the Ruby fork server with a seccomp-BPF filter installed using
  `SECCOMP_FILTER_FLAG_NEW_LISTENER` and
  `SECCOMP_FILTER_FLAG_WAIT_KILLABLE_RECV`. The second flag stops Ruby's
  signals from restarting notifications, and is the reason for the 5.19 floor.
- The filter returns `SECCOMP_RET_USER_NOTIF` for these syscalls and allows
  everything else untouched: `open`, `openat`, `openat2`, `stat`, `lstat`,
  `newfstatat`, `statx`, `access`, `faccessat`, `faccessat2`, `readlink`,
  `readlinkat`, `execve`, `execveat`.
- For each notification it reads the path argument from the tracee with
  `process_vm_readv`, resolves relative paths through `/proc/<pid>/cwd` and
  `/proc/<pid>/fd/<dirfd>`, records the path against the tracee's pid, and
  replies with `SECCOMP_USER_NOTIF_FLAG_CONTINUE`.
- The supervisor never needs the syscall's result. It records only "this path
  was consulted" and, when the spec finishes, snapshots the path's state.
- Paths opened for writing or creation are recorded as outputs and excluded
  from the input set, unless the scope read their contents first. A path that
  is read and then written is an input the scope changed itself; a run like
  that is never cached.

- Calls that carry `AT_EMPTY_PATH` (how glibc implements `fstat`) name a file
  descriptor, not a path. The filter allows them in the kernel without a
  notification.
- Installing the filter sets `no_new_privs`, so setuid programs such as
  `sudo` do not gain privileges under the harness.
- The supervisor keeps serving until every traced process has exited,
  including background processes the command leaves behind. The kernel
  signals that with a hang-up on the listener.
- A hang-up only counts once the command itself has exited. On GitHub's
  hosted runners (kernel 7.0.0-1017-azure) `poll` on the listener was
  observed to report `POLLERR` while the command was still running, about
  once in 300 traced runs. It has not been seen on kernel 6.18, and why the
  kernel does it is not known. Taking it for the end of tracing left the
  command blocked for good, which was the cause of intermittent hangs in CI.
  After such an event, or a hang-up that arrives early, the supervisor
  switches to a loop built on edge-triggered epoll, because `poll` would
  from then on return at once every time, and ends when the command has
  exited and the listener has been quiet for 200 ms.
  `LAZY_RSPEC_DISTRUST_HANGUP=1` starts in that loop, and
  `LAZY_RSPEC_EVENT_LOG=FILE` records each such event with what `poll`
  reported.
- An error while recording (the cache failing to store or plan) does not
  stop tracing; it is reported as a warning at the end. If tracing itself
  fails, the command is killed and the error reported, so nothing is left
  blocked on a supervisor that has stopped answering.

### Scopes

A scope is a labelled set of processes, in practice one spec file. Scopes are
controlled by markers sent through the traced syscall stream itself, so they
are ordered with respect to real file accesses:

- A process opens a scope for itself and its descendants by probing
  `/.lazy-rspec/mark/begin/<label>`, for example with `File.exist?`.
- Any process closes it by probing `/.lazy-rspec/mark/end/<label>`. The scope's
  path states are snapshotted at that point.
- Accesses outside any labelled scope belong to the root scope, which becomes
  the prelude set.
- Probing `/.lazy-rspec/mark/root-pause` and `root-resume` suspends recording
  of the root scope. The fork server wraps its search for spec files in
  these, because which files were selected is not an input to any one of
  them. Without this, adding a spec file would change a directory listing in
  the prelude and re-run everything.
- Any other marker is passed to the supervisor's cache logic. The probing
  process stays blocked in its syscall until the supervisor has handled the
  marker, so a marker is a synchronous call into the supervisor.
- Probing `/.lazy-rspec/mark/prelude-end` snapshots the root scope and stops
  recording it. The fork server sends this once boot and `before(:suite)`
  hooks are done. Without it, source files the parent reads to print a
  failure message would count as inputs of every spec.

A process seen for the first time is placed in the scope of its nearest
ancestor, found through `/proc/<pid>/status`. The supervisor holds
`/proc/<tid>` open for each known task; lookups through that descriptor fail
once the task is gone, so a reused pid is never mistaken for the old task.

### Ruby shim (gem)

- `lazy-rspec-runner` accepts `rspec`'s arguments. It applies the RSpec
  configuration, loads `rails_helper` or `spec_helper` once (override with
  `LAZY_RSPEC_PRELOAD`), runs `before(:suite)` hooks, then forks one child per
  spec file.
- The child opens its scope, loads the one spec file and runs its groups with
  a reporter that serialises every event (group and example start and finish,
  messages, deprecations, errors outside examples) into plain data and writes
  it to a pipe.
- The parent rebuilds stand-in example, group and exception objects from that
  data and feeds them to RSpec's real reporter, so any formatter works
  unchanged. The same plain data is what the result cache will store, so a
  skipped file's cached result can be replayed through the same path.
- The parent closes the scope after reaping the child.

Differences from plain `rspec`:

- A spec file that fails to load is reported as an error and the remaining
  files still run. `rspec` aborts the whole run.
- Filters that depend on other files do not cross file boundaries. A focused
  example (`fit`) restricts only its own file.
- `example_status_persistence_file_path`, and with it `--only-failures` and
  `--next-failure`, is not supported yet.
- Children exit without running `at_exit` handlers, because the handlers they
  inherit belong to the parent.
- With random ordering, files are shuffled by the seed and examples are
  shuffled within each file; examples from different files never interleave.

### Path states

Every consulted path is reduced to one state hash:

| State | Hash input |
|---|---|
| Absent | constant marker |
| Regular file that was opened or executed | BLAKE3 of contents |
| Regular file that was only stat'ed | constant "file exists" marker |
| Directory opened for listing | BLAKE3 of sorted entry names |
| Directory only stat'ed | constant "directory exists" marker |
| Symlink | target string, and the target is tracked as its own path |

A file that is only stat'ed contributes its existence and type, not its
contents. Globbing for spec files and Zeitwerk's directory scans stat every
file they pass; hashing contents there would make any edit invalidate every
spec. The cost is that a spec which depends on a file's size or mtime without
reading it is not invalidated when those change. Opening a path with
`O_DIRECTORY`, which Ruby's glob does to every entry, counts as a listing of a
directory and as an existence check of anything else.

### Input sets

- **Prelude set**: paths consulted while the fork server boots. Shared by
  every spec file.
- **Spec set**: paths consulted in the forked child.
- **Global key**: inputs that are not traced per path. Ruby version,
  `Gemfile.lock` hash, harness format version, and the files and environment
  variables named with `--global-file` and `--global-env`.
- Paths outside the project root (gems, the Ruby install) are not tracked
  individually. They are covered by the global key. Path gems inside the
  project root are tracked normally.
- Configurable ignore list, defaulting to `tmp/`, `log/`, `coverage/`,
  `storage/`, `.lazy-rspec/` and `.git/`. `.git/` is ignored because tools that shell out
  to git read its index, which changes on every commit.

### Merkle structure

```
trace hash
├── global key
├── prelude node   = H(sorted (relative path, state hash))   shared object
└── spec node      = H(sorted (relative path, state hash))
```

A separate directory Merkle tree over the workspace gives an O(1) "nothing
changed since the last run" check and narrows change detection to modified
subtrees.

All keys derive from content and project-relative paths, never timestamps or
absolute paths. Returning to a previously tested tree state hits the cache,
and so does a different machine with the same tree.

### Change detection

- `statx` sweep of every path referenced by stored traces.
- Local stat cache keyed on (inode, size, mtime ns, ctime ns) so unchanged
  files are not rehashed.
- Files whose mtime is too close to the time they were hashed are treated as
  racy and rehashed, as git does.
- The stat cache is a local, mutable optimisation. It is never shared and does
  not go through the store interface.

## Cache store

### Interface

The store holds immutable records. Normal operation only adds them, so
concurrent runs merge by set union without locks. Deletion happens only in
pruning.

```rust
trait Store {
    /// Write only if the key does not exist. Returns whether it was written.
    fn put_if_absent(&self, key: &str, bytes: &[u8]) -> Result<bool>;
    fn get(&self, key: &str) -> Result<Option<Vec<u8>>>;
    /// Keys directly under a prefix, most recently used first.
    fn list(&self, prefix: &str) -> Result<Vec<Listed>>;
    /// Note that a record was just used, so pruning keeps it. Best effort.
    fn touch(&self, key: &str) -> Result<()>;
    fn delete(&self, key: &str) -> Result<()>;
}
```

### Keys

| Key | Contents |
|---|---|
| `traces/<spec key>/<trace hash>` | prelude set hash, spec set entries, creation time, cached result |
| `sets/<set hash>` | a prelude set, stored once and referenced by many traces |

- `spec key` is the hash of the global key and the spec file's relative path.
- `trace hash` is the hash of the prelude set hash and the spec set hash.
- The cached result is the runner's serialised reporter events, opaque to the
  supervisor.
- Records are zstd-compressed.
- Only passing runs are stored. A stored failure could never justify a skip,
  so it would be dead weight.

### Backend mapping

| Operation | Filesystem | S3 | DynamoDB (not built) |
|---|---|---|---|
| `put_if_absent` | write temp file, then `link()` so an existing key wins | `PutObject` with `If-None-Match: *` | `PutItem` with `attribute_not_exists` |
| `get` | read file | `GetObject` | `GetItem` |
| `list` | read directory, sort by mtime | `ListObjectsV2` with a delimiter | `Query` on partition key = spec key |
| `touch` | set mtime | `CopyObject` onto itself, which resets LastModified | refresh TTL attribute |
| `delete` | unlink | `DeleteObject` | `DeleteItem` |
| Expiry | `cache prune` by mtime | lifecycle rule | TTL attribute |

DynamoDB items are limited to 400 KB. Keeping the prelude in a shared `sets/`
record and compressing traces keeps records small; a record that still
exceeds the limit will need chunking in that backend.

The filesystem backend lives in `.lazy-rspec/store/`.

### The S3 backend

`src/s3.rs` implements the store on S3 with the AWS SDK for Rust.

- Credentials come from the SDK's default chain: environment variables,
  shared config and credentials files, SSO, web identity, and container and
  instance roles. The region comes from the environment or the profile and
  defaults to `us-east-1`; instance metadata is not asked for it, which off
  EC2 would only add seconds of waiting.
- The store interface is synchronous, so the store owns a two-thread Tokio
  runtime and blocks on each call. The runtime and client are created on
  first use, not at construction, because the supervisor forks the traced
  command while it is still single-threaded. The runtime's threads block
  all signals, so the supervisor's interval timer keeps reaching its main
  thread.
- The SDK's HTTP client is configured explicitly for two things it does not
  do by default: trusting `AWS_CA_BUNDLE`, and using the proxy named by
  `HTTPS_PROXY` and `NO_PROXY`.
- A custom endpoint (`AWS_ENDPOINT_URL_S3` or `AWS_ENDPOINT_URL`) is
  addressed path style, with the SDK's optional integrity checksums turned
  off, since not every S3-compatible service accepts them. AWS buckets are
  addressed virtual-hosted style, or path style when the name has a dot.
- The SDK retries transport errors, throttling and 5xx answers. A 409 from
  a conflicting conditional write is retried here.
- The service must support conditional writes. AWS S3 has since August
  2024.
- The SDK makes the release binary about 19 MB stripped and a release build
  about two and a half minutes, against roughly 2 MB and well under a
  minute without it.

Using S3 directly for every lookup would cost a round trip or more per spec
file, one after another. `lazy-rspec run --remote` therefore keeps working
against the local filesystem store and wraps it in a sync layer
(`src/sync.rs`):

1. The plan is first answered from the local store alone.
2. For the spec files it could not answer, the remote traces are listed and
   those missing locally are downloaded, sixteen requests at a time. Those
   spec files are then looked up again.
3. A prelude set missing locally is fetched when a trace first refers to
   it.
4. When the run ends, the records it stored are uploaded and the remote
   records it used are touched, again in parallel.

A run the local store answers in full makes no request to S3. The remote
store is an optimisation: after the first failure it is left alone for the
rest of the run, which carries on locally and reports the failure once.

**Expiry.** A cache hit touches a record only if it was last marked as used
more than a day ago, which bounds S3 to one `CopyObject` per record per day.
A downloaded record keeps its remote LastModified as its local age, so the
rule holds across machines, including CI machines that start with an empty
local store. A lifecycle rule on the prefix then expires only records that
went unused. If a prelude set expires while traces still refer to it, those
traces stop matching, the specs run once, and the run uploads the set again.

Measured against a local mock S3 server on a 200-spec-file project: a
second machine with an empty local store fetched 201 records and replayed
everything in 1.5 s; a run answered locally took 0.24 s with `--remote` and
0.21 s without. Latency to a real region will add to the first figure.

The backend is tested against an in-process stand-in and, in CI, two
independent servers: `moto`, and Versity
Gateway, which rejects wrongly signed requests. It has not been run against
AWS S3 itself beyond confirming that a signed request with invalid
credentials reaches S3 over TLS and is rejected as such.

### Sharing between machines

Nothing in a key or record depends on the machine or the checkout path:

- Spec keys hash the Ruby version string, `Gemfile.lock`, the named global
  inputs and the spec file's relative path.
- Trace and set entries use project-relative paths and content hashes. Paths
  outside the project are not recorded at all.
- A cached result does mention absolute paths, in backtraces and example
  metadata. It is stored with the root it was recorded under and rewritten to
  the current root when replayed.

The stat cache, `.lazy-rspec/statcache`, is the one machine-local file. It
sits outside the store and should not be shared.

So a store can be restored into a fresh clone as a CI cache, and stores from
parallel jobs can be combined:

- `lazy-rspec cache merge DIR...` copies in every record the local store
  lacks, prelude sets before traces. A record is rejected if it does not
  decode or its contents do not hash to its name.
- Concurrent runs may also write to one store directly; `put_if_absent` is
  atomic.

A shared result is only as trustworthy as the match between environments.
Anything that differs between machines and affects results, but is not a
project file, has to be named with `--global-env` or `--global-file`.

### Pruning

`lazy-rspec cache prune [--keep-days N]` removes:

- traces not written or served within N days (default 30). A cache hit
  touches the trace and its prelude set;
- traces beyond the newest 16 for a spec file, which lookups never reach;
- prelude sets no remaining trace refers to, once they are a day old. The
  day's grace protects a set whose first trace a running job is about to
  store.

`lazy-rspec run` prunes with the defaults once a day. Pruning racing with a
run can at worst leave a trace whose prelude set is gone; that trace never
matches, and the next run that stores a trace re-creates the set.

## Run flow

`lazy-rspec run -- RSPEC_ARGS` starts the fork server under the tracer. The
two talk through files in a private run directory, `.lazy-rspec/run-<pid>/`,
and marker probes.

1. The runner applies the RSpec configuration and works out the list of spec
   files, without loading the app.
2. **Plan.** The runner writes the list and probes the `plan` marker. For each
   file the supervisor tries its stored traces, newest first, at most 16. A
   trace matches when every path in its prelude set and its spec set has the
   same state now. Path states are computed once per run and shared between
   traces. For each match the supervisor hands the cached result back.
3. If every file matched, the runner never loads the spec helper. It replays
   the cached results through RSpec's reporter and exits.
4. Otherwise it loads the helper, runs `before(:suite)` hooks and sends
   `prelude-end`. Then, in order, it replays each matched file and forks a
   child for each unmatched one.
5. When a child finishes, the runner writes its result and sends the end
   marker. If the file passed, the supervisor stores a trace.

A result is not stored when:

- the file failed, crashed or did not run in full (`--fail-fast`, interrupt);
- example filters are active (`file:line`, `--tag`, `-e`, focus) or the run is
  a `--dry-run`. Such runs are not served from the cache either, since a
  cached result always describes the whole file;
- an input changed on disk after the scope first looked at it. Each path's
  first access is timestamped with the kernel's coarse clock, the same clock
  it stamps files with, and compared with the file's ctime when the scope
  closes;
- any file access could not be resolved to a path.

The supervisor prints one summary line to stderr, leaving the formatter's
output on stdout untouched.

## Rails support

Tested against Rails 8.1 with rspec-rails and SQLite.

- **Eager loading is forced off.** With eager loading every app file is read
  while the app boots, lands in the prelude, and any change invalidates every
  spec. Before loading `rails_helper` the runner defines a Railtie whose
  `before_initialize` hook sets `config.eager_load = false`. The hook runs
  after `config/environments/test.rb`, whose generated default turns eager
  loading on when `CI` is set. After boot the runner checks the setting and
  aborts if it is on.
- **bootsnap is disabled.** `lazy-rspec run` sets `DISABLE_BOOTSNAP=1`, so
  every `require` and autoload reads its source file directly and no cache
  under `tmp/` can stand in for a file access. `lazy-rspec trace` does not set
  it.
- **Autoload directories.** Zeitwerk lists every directory under `app/` while
  the app boots. Tracking those listings would put "a file was added under
  app/" into every spec's inputs. For directories named with `--autoload-dir`
  (default `app` and `lib` when `config/application.rb` exists) a listing
  counts only as "the directory exists". Each file a spec actually loads is
  still tracked by content, so edits, deletions and renames are caught. The
  accepted gap: a new file there does not invalidate specs that would now
  resolve a constant to it, and code that globs those directories itself does
  not notice additions.
- **Spec files are left out of every directory listing.** rspec-rails globs
  `spec/**/*_spec.rb` during boot. Which spec files exist is not an input to
  any one of them, and each is tracked by its own contents. Any other new
  file under `spec/`, such as a support file, still re-runs everything.
- **`storage/` is ignored by default,** alongside `tmp/` and `log/`. It holds
  SQLite databases, which change during every run.
- **Forking.** ActiveRecord re-establishes its connections in each child
  without help from the runner. `before(:suite)` hooks run once in the fork
  server.
- **Files Rails loads at boot are shared inputs.** `db/schema.rb` when the
  helper loads it, initializers, routes, and every module under
  `app/helpers` are read before the first fork, so editing one re-runs every
  spec.

## Performance

All figures are from the development container (4 cores, Linux 6.18). Treat
them as ratios, not absolutes.

### Plain Ruby, synthetic

`bench/synthetic.rb` generates 200 spec files, each requiring a shared
library and three of its own, with four examples per file.

| Run | No work per file | 20 ms work per file |
|---|---|---|
| `rspec` | 0.36 s | 4.56 s |
| Fork server alone, no tracing | 1.68 s | 6.06 s |
| `lazy-rspec run`, empty cache | 2.12 s | 6.34 s |
| `lazy-rspec run`, nothing changed | 0.23 s | 0.22 s |
| `lazy-rspec run`, one library edited | 0.30 s | 0.30 s |
| `lazy-rspec run`, one spec file edited | 0.30 s | 0.34 s |
| `lazy-rspec run`, shared library edited | 2.01 s | 6.25 s |

- Running a spec file costs about 9 ms more than under `rspec`: roughly 7 ms
  to fork, load and report, and 2 ms of tracing.
- A run with everything cached costs about 0.2 s whatever the suite size
  here: starting Ruby, loading rspec-core, verifying 200 traces and
  replaying them.
- The fork server loads RSpec's expectation and mocking libraries once,
  before the first fork. Leaving that to each child cost another 40 ms per
  spec file.

### Rails

A seven-spec-file Rails 8.1 app:

| Run | Wall time |
|---|---|
| `bundle exec rspec` (bootsnap warm) | 0.8 to 1.4 s |
| `lazy-rspec run`, empty cache | 2.9 s |
| `lazy-rspec run`, three files to run | 2.4 s |
| `lazy-rspec run`, everything cached | 0.4 s |

Booting Rails without bootsnap makes about 118,000 traced syscalls, 96% of
them for gem and Ruby files outside the project. Each is a round trip to the
supervisor, about 13 µs here, which adds roughly 1.5 s to the boot. That is
paid once per run that has anything to run. Two things keep it down:

- `SECCOMP_USER_NOTIF_FD_SYNC_WAKE_UP` (Linux 6.6) hands the CPU directly
  between tracee and supervisor. It halved traced boot time. Older kernels
  work without it.
- Absolute paths outside the project are recognised from the raw string and
  dropped before any per-task work.

The harness pays off when the time saved by skipped spec files exceeds the
slower boot plus 9 ms per file that does run. On a small suite it does not,
unless nothing changed.

## Soundness testing

`tests/soundness.rs` generates a project with a known dependency graph: spec
files require libraries that require each other, read data files, test
optional files for existence, and glob a directory. Each spec writes the
value it computed from those inputs into its example description, so its
output is a fingerprint of what it saw.

After each random mutation the test checks:

- **Soundness.** The cached run prints exactly what a from-scratch run
  prints. A spec wrongly served from cache would show a stale value.
- **Precision.** The spec files re-run are exactly those whose inputs are in
  a state not seen before. A mutation that restores an earlier state must be
  served by the trace recorded then.

Mutations: edit a library's value, add a comment to one, rewrite one with
identical contents, edit a data file, create or delete an optional file,
edit an optional file's contents, add or remove a globbed file, edit a
globbed file's contents, add, edit or remove a file that shadows a library
earlier on the load path, edit a spec file, edit an unrelated file. Edits
keep file sizes constant and follow the previous run immediately, which
exercises the stat cache's handling of racy timestamps.

The default run covers 90 mutations over three seeds. The ignored soak test
covers 480 more over twelve seeds. Both pass with no stale result and no
unnecessary re-run. The test covers plain Ruby only; Rails behaviour is
covered by the scripted scenario in `tests/rails.rs`.

## Packaging

The gem ships two executables. `lazy-rspec-runner` is the Ruby fork server.
`lazy-rspec` is a small Ruby launcher that finds the supervisor binary and
execs it, passing the command that starts the fork server with the same Ruby
and the same copy of the gem. Under `bundle exec` the fork server inherits
the bundle through `RUBYOPT`.

The binary is found at `$LAZY_RSPEC_BIN`, then `libexec/lazy-rspec` in the
gem, then `target/release/lazy-rspec` for a source checkout.

- The source gem includes the Rust sources. Its extension step runs
  `cargo build --release --locked` and installs the result to `libexec/`.
- A precompiled platform gem carries `libexec/lazy-rspec` and has no
  extension step.

## Known limits and risks

- **Signals.** While a traced syscall waits for the supervisor to pick up its
  notification, the wait is interruptible. If a signal with a handler
  arrives in that window, and the handler was installed without `SA_RESTART`
  (Ruby installs its handlers that way), the syscall fails with `EINTR`.
  Programs do not expect that from `open` or `stat`: Ruby raises
  `Errno::EINTR` from `File.read`, and `File.exist?` returns false for a file
  that exists. `SECCOMP_FILTER_FLAG_WAIT_KILLABLE_RECV` closes the window
  only after the supervisor has received the notification.
  - Measured with a signal every 200 µs: 0.5% of traced `stat` calls failed
    (5.5% on a kernel without `SECCOMP_USER_NOTIF_FD_SYNC_WAKE_UP`), against
    none untraced. The window is about a microsecond per traced syscall.
  - Ruby 3.3 and newer do not signal themselves in normal operation, so a
    suite is exposed only when something sends the test process a signal it
    traps: a signal-based sampling profiler, or `trap` handlers under load.
  - Ruby 3.2 and older are more exposed: under a stream of signals Ruby 3.2
    raised `Errno::EINTR` from `File.read` where Ruby 3.3 retried the open.
    The gem requires Ruby 3.3.
  - A handler installed with `SA_RESTART` is safe: the kernel restarts the
    syscall and the supervisor is notified again. Every notification,
    markers included, is handled idempotently for that reason.
  - Removing the limit needs a different interception mechanism. Under
    ptrace with a seccomp filter the tracee stops in a state signals cannot
    interrupt. That backend is not built; it would cost more per syscall.

- **Untraced inputs.** Database contents, network responses, time and random
  seeds are not observed. Specs that depend on them can be wrongly skipped.
  A per-file opt-out marks a spec as never cacheable.
- **New files in autoload directories.** See Rails support above.
- **Coverage tools.** Children skip `at_exit` handlers, so a tool such as
  SimpleCov that reports from one does not see their results. Untested.
- **Isolation differs from plain `rspec`.** Global state no longer leaks
  between spec files, which can expose or hide order-dependent tests.
- **Sandboxes.** seccomp user-notify does not work under some sandboxes such
  as gVisor. There is no fallback in v1; the harness will fail with a clear
  message.
- **Only one seccomp listener** may exist in a filter chain. Running inside
  another tool that already uses user-notify will fail.

## Milestones

1. **Tracer (done).** Supervisor, seccomp filter, path resolution, path-state
   hashing, stat cache. Tested against small C and Ruby programs.
2. **Fork server (done).** Ruby gem, per-file forking, result pipe, RSpec formatter
   integration, attribution by pid.
3. **Store and skip logic (done).** Store trait, filesystem backend, trace records,
   verification, cached result reporting.
4. **Rails (done).** Zeitwerk, disabling bootsnap and eager loading, schema inputs,
   autoload directory handling. Tested against a generated Rails app.
5. **CI sharing (done).** Relative-path audit, merge of stores from concurrent runs,
   pruning.
6. **Soundness suite and benchmarks (done).** Mutate, add, delete and rename files
   and assert exactly the affected spec files re-run. Measure tracing
   overhead and no-change run time.
