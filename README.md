# lazy-rspec

Run only the RSpec files whose inputs changed. lazy-rspec traces the system
calls a spec makes, hashes every project file it consulted, and will skip the
spec next time if those hashes are unchanged.

Linux only (x86_64 and aarch64), kernel 5.19 or newer. See
[DESIGN.md](DESIGN.md) for the architecture and milestones.

## Status

Milestones 1 and 2 of 6 are implemented: the tracer and the RSpec fork
server. The result cache and spec skipping are not built yet, so every spec
file still runs every time.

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

## Tracing a command

```bash
target/release/lazy-rspec trace --stats -- ruby main.rb
```

This runs the command, exits with its status, and writes a report to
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
