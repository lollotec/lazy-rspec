# Security policy

## Reporting a vulnerability

Please do not open a public issue for a security problem. Report it
privately through GitHub: on the repository's **Security** tab, choose
**Report a vulnerability**.

Include the lazy-rspec version, the kernel and Ruby versions, and the steps
to reproduce.

## Supported versions

Only the latest release receives security fixes.

## What is in scope

lazy-rspec installs a seccomp filter on the test process and supervises its
file system calls, and it can read and write a cache shared between machines.
Reports in these areas are especially welcome:

- A way for a traced process to make the supervisor act outside the project
  on its behalf.
- A crafted cache entry, local or from a shared S3 location, that makes
  lazy-rspec execute code, write outside `.lazy-rspec/`, or report a result
  that was never produced.
- Credentials or file contents leaking into the cache or into logs.

A shared cache is trusted by design: anyone who can write to the store can
decide which spec files other machines skip. Give write access only to the
machines you would trust to run your test suite.
