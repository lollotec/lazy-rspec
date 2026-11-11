# lazy-rspec

Run only the RSpec files whose inputs changed. lazy-rspec traces the system
calls a spec makes, hashes every project file it consulted, and will skip the
spec next time if those hashes are unchanged.

Linux only (x86_64 and aarch64), kernel 5.19 or newer. See
[DESIGN.md](DESIGN.md) for the architecture and milestones.

## Status

Milestones 1 to 3 of 6 are implemented: the tracer, the RSpec fork server and
the result cache. Plain Ruby projects work end to end. Rails support, cache
sharing between machines, and packaging the binary with the gem are not built
yet.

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

The Rust end-to-end tests need `cc` and `ruby` (with `rspec-core`) on `PATH`
and skip the cases that use them when they are missing.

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
