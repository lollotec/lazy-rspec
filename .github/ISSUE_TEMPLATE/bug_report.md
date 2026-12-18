---
name: Bug report
about: Something lazy-rspec did wrong
labels: bug
---

**What happened**

**What you expected**

**How to reproduce**

The commands you ran, and a small project that shows the problem if you can
share one.

**Environment**

- lazy-rspec version:
- Installed from: release gem / git / Nix
- Kernel (`uname -r`):
- Ruby (`ruby --version`):
- Rails version, if it is a Rails app:
- Running in a container or sandbox? Which one:

**Event log**

For a hang or a spec file that was wrongly skipped or re-run, run again with
`LAZY_RSPEC_EVENT_LOG=/tmp/lazy-rspec-events.log` and paste that file's
contents.
