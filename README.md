# lazy-rspec

Run only the RSpec files whose inputs changed. lazy-rspec traces the system
calls a spec makes, hashes every project file it consulted, and will skip the
spec next time if those hashes are unchanged.

Linux only (x86_64 and aarch64), kernel 5.19 or newer. See
[DESIGN.md](DESIGN.md) for the architecture and milestones.

## Status

All six planned milestones are implemented: the tracer, the RSpec fork
server, the result cache, Rails support, cache sharing, and a randomised
soundness suite with benchmarks. Not done: packaging the Rust binary with the
gem, parallel workers, watch mode, and the S3 and DynamoDB store backends.

## Usage

```bash
lazy-rspec run -- spec/models --format documentation
```

Everything after `--` is passed to RSpec. The first run executes every spec
file and records what each one read. Later runs skip any spec file whose
recorded inputs are unchanged and replay its cached result through the
formatter, so the output is the same as a full run. If nothing changed, the
app is never booted.

A summary goes to stderr:

```
lazy-rspec: 212 spec files: 209 unchanged and replayed from cache, 3 run
```

Until the binary ships with the gem, tell it how to start the fork server:

```bash
target/release/lazy-rspec run --runner "ruby -I/path/to/lazy-rspec/lib /path/to/lazy-rspec/exe/lazy-rspec-runner" -- spec
```

What is never cached: failing files, runs with example filters (`file:line`,
`--tag`, focus), and files that modify their own inputs. Inputs the tracer
cannot see, such as database contents, network responses and the clock, do
not invalidate anything; name extra files and environment variables with
`--global-file` and `--global-env`. The cache lives in `.lazy-rspec/`; delete
it to start over.

## Rails

Add the gem to the `development, test` group and run from the app root; with
a `Gemfile` present the fork server is started through `bundle exec`.

- Eager loading and bootsnap are switched off for the run, whatever
  `config/environments/test.rb` and `CI` say.
- Editing a model, controller, view or locale file re-runs the spec files
  that loaded it. Editing something Rails reads while booting (an
  initializer, `db/schema.rb`, any helper module) re-runs everything.
- Adding a file under `app/` or `lib/` re-runs nothing by itself. See
  `--autoload-dir` in `lazy-rspec --help` and the Rails section of the design
  for the trade-off.
- Database contents are not tracked. `storage/`, `tmp/` and `log/` are
  ignored.

Tracing makes a Rails boot noticeably slower (about 1.5 s on a small app in
our test container), and each spec file that runs costs about 9 ms more than
under `rspec`. A run that executes most of the suite is therefore slower
than plain `rspec`; a run where nothing changed skips the boot entirely.
Figures are in the design's Performance section.

## Sharing the cache in CI

The cache is `.lazy-rspec/store/`. Its contents do not depend on the machine
or the checkout path, so it can be saved and restored like any CI cache:

1. Restore `.lazy-rspec/store/` from the cache of the target branch.
2. Run `lazy-rspec run`.
3. Save `.lazy-rspec/store/` again.

When the suite is split across parallel jobs, have each job upload its store
and combine them in a final step:

```bash
lazy-rspec cache merge job-1/store job-2/store job-3/store
```

Other maintenance commands:

```bash
lazy-rspec cache stats
```

```bash
lazy-rspec cache prune --keep-days 14
```

`run` prunes traces unused for 30 days by itself, once a day. Do not share
`.lazy-rspec/statcache`; it is specific to one checkout.

A cached result assumes the environment it was recorded in. If results
depend on something that differs between machines and is not a project file,
name it with `--global-env` or `--global-file` so it becomes part of the
cache key.

## Build and test

```bash
cargo build --release
```

```bash
cargo test
```

```bash
bundle exec rspec
```

A longer randomised soundness soak, and a benchmark on a generated project:

```bash
cargo test --release --test soundness -- --ignored
```

```bash
ruby bench/synthetic.rb 200 20
```

The Rust end-to-end tests need `cc` and `ruby` (with `rspec-core`) on `PATH`,
and the Rails test needs the `rails`, `rspec-rails` and `sqlite3` gems. Cases
whose tools are missing are skipped.

## Running specs through the fork server

`lazy-rspec-runner` takes the same arguments as `rspec`. It boots the spec
helper once and runs each spec file in its own forked process:

```bash
ruby -Ilib exe/lazy-rspec-runner spec/models --format documentation
```

Run it under the tracer to see which files each spec file depends on:

```bash
target/release/lazy-rspec trace --stats -- ruby -Ilib exe/lazy-rspec-runner
```

The report then has one scope per spec file, plus the root scope holding
everything read while booting.

## Inspecting dependencies

`trace` runs any command and reports what it read, without caching anything:

```bash
target/release/lazy-rspec trace --stats -- ruby main.rb
```

It runs the command, exits with its status, and writes a report to
`.lazy-rspec/last-trace`. The report is tab-separated:

| Line | Fields |
|---|---|
| `S` | scope label (empty for the root scope), set hash, number of inputs |
| `P` | state kind, state digest, access flags, project-relative path |
| `O` | path the scope wrote to; outputs are not inputs |

State kinds are `absent`, `file` (contents hashed), `file-exists`, `dir`
(entries hashed), `dir-exists`, `other` and `error`. Access flags are `r`
(opened for reading), `l` (opened as a directory), `p` (stat, access or
readlink) and `x` (executed).

A traced process starts a scope for itself and its children by probing a
marker path, and ends it the same way:

```ruby
File.exist?("/.lazy-rspec/mark/begin/spec/models/user_spec.rb")
# ... load and run the spec file ...
File.exist?("/.lazy-rspec/mark/end/spec/models/user_spec.rb")
```
