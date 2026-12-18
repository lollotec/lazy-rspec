# lazy-rspec

[![CI](https://github.com/lollotec/lazy-rspec/actions/workflows/ci.yml/badge.svg)](https://github.com/lollotec/lazy-rspec/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

Run only the RSpec files whose inputs changed. lazy-rspec traces the system
calls a spec makes, hashes every project file it consulted, and will skip the
spec next time if those hashes are unchanged.

Linux only (x86_64 and aarch64), kernel 5.19 or newer; Ruby 3.3 or newer. See
[DESIGN.md](DESIGN.md) for the architecture and milestones.

## Status

All six planned milestones are implemented, and the gem is packaged with its
binary and an S3 store backend. Not done: parallel workers, watch mode, and
a DynamoDB store backend.

## Install

lazy-rspec is not published to rubygems.org and is not going to be. Install
it from a GitHub release or straight from this repository. Because the name
is not registered on rubygems.org, do not add a bare `gem "lazy_rspec"` to a
`Gemfile`: use one of the forms below, which say where the gem comes from.

In the examples, replace `v0.1.0` with the
[release](https://github.com/lollotec/lazy-rspec/releases) you want.

### From a release (precompiled)

Each release carries `lazy_rspec-native.gem`, which has the supervisor binary
inside, so nothing is compiled on install. It is built for x86_64 Linux with
glibc. On aarch64, or with another libc, install from the repository instead.

For a project that uses Bundler, unpack the gem into the project and point
the `Gemfile` at it:

```bash
curl -fsSLO https://github.com/lollotec/lazy-rspec/releases/download/v0.1.0/lazy_rspec-native.gem
```

```bash
gem unpack lazy_rspec-native.gem --target vendor
```

```bash
gem spec lazy_rspec-native.gem --ruby > vendor/lazy_rspec-native/lazy_rspec.gemspec
```

```ruby
group :development, :test do
  gem "lazy_rspec", path: "vendor/lazy_rspec-native"
end
```

Commit `vendor/lazy_rspec-native`, or run the three commands in CI before
`bundle install`.

Without Bundler, install the gem directly:

```bash
gem install --no-document https://github.com/lollotec/lazy-rspec/releases/download/v0.1.0/lazy_rspec-native.gem
```

and run `lazy-rspec` without `bundle exec`.

### From the repository (compiled on install)

Add the gem to your `Gemfile`, pinned to a release tag:

```ruby
group :development, :test do
  gem "lazy_rspec", git: "https://github.com/lollotec/lazy-rspec", tag: "v0.1.0"
end
```

Leave out `tag:` to follow `main`. Installing this way compiles the
supervisor, a Rust binary, so it needs a [Rust toolchain](https://rustup.rs)
and a C compiler, and takes a few minutes, most of it the AWS SDK. Each
release also carries `lazy_rspec.gem`, the same source as a gem file, which
compiles the same way under `gem install`.

To compile once and reuse the result on other machines, build your own
precompiled gem (see Packaging below).

### With Nix

The repository is a flake. To run lazy-rspec without installing the gem:

```bash
nix run github:lollotec/lazy-rspec -- run -- spec
```

It starts the fork server with whichever `ruby` is on `PATH`, so run it where
your project's Ruby and gems are available (under `bundle exec`, or in your
project's own dev shell).

For working on lazy-rspec itself, `nix develop` gives a shell with the Rust
and Ruby toolchains. Gems install into `.gems/` in the checkout:

```bash
nix develop
```

```bash
bundle install && cargo test && bundle exec rspec
```

The tracer needs seccomp, which Nix's build sandbox does not allow, so the
package build skips the test suite; run it from the dev shell.

## Usage

```bash
bundle exec lazy-rspec run -- spec/models --format documentation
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

What is never cached: failing files, runs with example filters (`file:line`,
`--tag`, focus), and files that modify their own inputs. Inputs the tracer
cannot see, such as database contents, network responses and the clock, do
not invalidate anything; name extra files and environment variables with
`--global-file` and `--global-env`. The cache lives in `.lazy-rspec/`; delete
it to start over. `lazy-rspec --help` lists every option.

## Rails

Run `bundle exec lazy-rspec run` from the app root.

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

## Known limitation: signals

If the test process receives a signal that it traps while it is opening or
stat-ing a file, that one call can fail under lazy-rspec: `File.read` raises
`Errno::EINTR`, or `File.exist?` returns false. The window is about a
microsecond per file call, so ordinary suites are not affected, but a
signal-based sampling profiler running inside the suite will hit it. Ruby
3.2 and older signal themselves constantly and are not supported. Details
are under "Known limits and risks" in the design.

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

### Sharing through S3

Instead of passing the store around as a CI cache, every machine can share
one S3 location:

```bash
bundle exec lazy-rspec run --remote s3://my-bucket/lazy-rspec/my-app -- spec
```

or set `LAZY_RSPEC_REMOTE` once. A run still works against the local cache.
For the spec files the local cache cannot answer, it downloads their traces
from S3 before deciding what to run, and it uploads the traces it records
when it finishes. A run the local cache answers in full makes no request to
S3. If S3 cannot be reached, the run carries on locally and prints a
warning.

- **Credentials** are found the way the AWS CLI finds them, through the AWS
  SDK's default chain: environment variables, `~/.aws` profiles
  (`AWS_PROFILE`), SSO, web identity, and container and instance roles. If
  none are found the run carries on locally with a warning.
- **Region** comes from `AWS_REGION`, `AWS_DEFAULT_REGION` or the profile,
  and defaults to `us-east-1`.
- **Permissions** needed on the bucket: `s3:ListBucket`, and `s3:GetObject`
  and `s3:PutObject` under the prefix.
- **Expiry**: add a lifecycle rule that expires objects under the prefix
  after, say, 30 days. A record that is used gets its age reset, at most
  once a day, so the rule removes only what has gone unused.
- **Other services**: set `AWS_ENDPOINT_URL_S3` (or `AWS_ENDPOINT_URL`) for
  an S3-compatible service. It must support conditional writes
  (`If-None-Match: *` on `PutObject`).
- `HTTPS_PROXY`, `NO_PROXY` and `AWS_CA_BUNDLE` are honoured.

To copy whole stores in either direction:

```bash
lazy-rspec cache push s3://my-bucket/lazy-rspec/my-app
```

```bash
lazy-rspec cache merge s3://my-bucket/lazy-rspec/my-app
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

## Packaging

```bash
rake gem:source
```

builds `pkg/lazy_rspec.gem`, which compiles the binary when installed.

```bash
rake gem:native
```

builds `pkg/lazy_rspec-native.gem` for this machine's architecture with the
binary inside, so installing it needs no Rust toolchain. The binary links
against the build machine's glibc; build it on the oldest distribution you
need to support.

Pushing a `v*` tag runs CI, which builds both gems and attaches them to a
GitHub Release. The release is the only place the gems are published; the
tag must match the gem version. See Install above for using them.

In a source checkout the `lazy-rspec` executable uses
`target/release/lazy-rspec`, and `LAZY_RSPEC_BIN` overrides the location.

## Running the pieces separately

`lazy-rspec-runner` is the fork server on its own. It takes the same
arguments as `rspec`, boots the spec helper once and runs each spec file in
its own forked process, without tracing or caching:

```bash
bundle exec lazy-rspec-runner spec/models --format documentation
```

## Inspecting dependencies

`trace` runs any command and reports what it read, without caching anything:

```bash
bundle exec lazy-rspec trace --stats -- ruby main.rb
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

## Contributing and license

See [CONTRIBUTING.md](CONTRIBUTING.md) for how to build, test and send
changes, and [SECURITY.md](SECURITY.md) for reporting a vulnerability.
lazy-rspec is released under the [MIT License](LICENSE).
