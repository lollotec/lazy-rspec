# lazy-rspec

Run only the RSpec files whose inputs changed. lazy-rspec traces the system
calls a spec makes, hashes every project file it consulted, and will skip the
spec next time if those hashes are unchanged.

Linux only (x86_64 and aarch64), kernel 5.19 or newer. See
[DESIGN.md](DESIGN.md) for the architecture and milestones.

## Status

Milestone 1 of 6 is implemented: the tracer. RSpec integration, the result
cache and spec skipping are not built yet.

## Build and test

```bash
cargo build --release
```

```bash
cargo test
```

The end-to-end tests need `cc` and `ruby` on `PATH` and skip the cases that
use them when they are missing.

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

State kinds are `absent`, `file`, `dir` (entries were read), `dir-exists`,
`other` and `error`. Access flags are `r` (opened for reading), `p` (stat,
access or readlink) and `x` (executed).

A traced process starts a scope for itself and its children by probing a
marker path, and ends it the same way:

```ruby
File.exist?("/.lazy-rspec/mark/begin/spec/models/user_spec.rb")
# ... load and run the spec file ...
File.exist?("/.lazy-rspec/mark/end/spec/models/user_spec.rb")
```
