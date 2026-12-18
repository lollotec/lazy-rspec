# Changelog

Notable changes to lazy-rspec. Versions follow
[Semantic Versioning](https://semver.org).

## 0.1.1 (2026-12-18)

- Added the MIT `LICENSE` file, which now ships in the gems.
- The repository lives at `github.com/lollotec/lazy-rspec`; install
  instructions and package metadata point there.

## 0.1.0 (2026-12-01)

First release.

- Syscall tracer built on seccomp user notifications (Linux 5.19 or newer,
  x86_64 and aarch64).
- RSpec fork server: boots once and runs each spec file in its own process.
- Result cache: spec files whose traced inputs are unchanged are skipped and
  their results replayed through the formatter.
- Rails support.
- A cache that can be shared between machines: mergeable stores and an S3
  backend.
- Source and precompiled (x86_64 Linux) gems attached to each GitHub
  Release; a Nix flake.
