# Contributing to lazy-rspec

Bug reports, fixes and improvements are welcome. For anything larger than a
small fix, please open an issue first so the approach can be agreed before
you spend time on it. [DESIGN.md](DESIGN.md) explains how the pieces fit
together and why.

## What you need

- Linux on x86_64 or aarch64 with kernel 5.19 or newer. The tracer relies on
  seccomp user notifications, so macOS, Windows and some sandboxes (gVisor,
  for example) cannot run the test suite.
- A [Rust toolchain](https://rustup.rs) and a C compiler.
- Ruby 3.3 or newer.

With Nix, `nix develop` gives a shell that has all of it.

## Build and test

```bash
bundle install
```

```bash
cargo build --release
```

```bash
cargo test
```

```bash
bundle exec rspec
```

The Rust end-to-end tests need `cc` and `ruby` (with `rspec-core`) on `PATH`,
and the Rails test needs the `rails`, `rspec-rails` and `sqlite3` gems. A
test whose tools are missing is skipped; set `LAZY_RSPEC_NO_SKIP=1` to make
it fail instead, as CI does.

If you change the tracer, the store or the skip logic, also run the longer
soundness soak:

```bash
cargo test --release --test soundness -- --ignored
```

## Before you open a pull request

CI runs these, and a pull request needs them to pass:

```bash
cargo fmt --check
```

```bash
cargo clippy --all-targets --locked -- -D warnings
```

- Add or update tests for the behaviour you change. A change that could make
  lazy-rspec skip a spec file it should have run needs a test in
  `tests/soundness.rs`.
- Update `README.md` and `DESIGN.md` when behaviour or a documented limit
  changes, and add a line to `CHANGELOG.md` under "Unreleased".
- Keep each pull request to one change.

## Reporting bugs

Please include the kernel version (`uname -r`), the Ruby version, the
lazy-rspec version, and the commands you ran. For a hang or a wrong skip, a
run with `LAZY_RSPEC_EVENT_LOG=/tmp/lazy-rspec-events.log` set, and the
contents of that file, helps a great deal.

Security problems should not go in a public issue. See
[SECURITY.md](SECURITY.md).

## Licence

By contributing you agree that your contribution is licensed under the
[MIT License](LICENSE).
