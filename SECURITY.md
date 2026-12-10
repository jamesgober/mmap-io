# Security policy

## Reporting a vulnerability

Report privately through GitHub: **Security > Report a vulnerability**
on this repository (private vulnerability reporting). Please do not open
a public issue for a suspected vulnerability.

Useful in a report: the mmap-io version, the operating system and file
system, a minimal program or test that shows the problem, and what you
expected instead.

## What counts

- **Soundness:** undefined behaviour reachable from the safe API, for
  example a `&[u8]` whose bytes change while it is alive, a read or
  write outside a mapping, or a data race between views.
- **Durability:** a flush or sync that reports success for data that
  was not written, or a documented durability guarantee that does not
  hold.
- **Resource safety:** a file created, truncated or deleted that the
  caller did not ask for.

Not in scope, because the crate documents them as the caller's
responsibility (see [docs/SAFETY.md](docs/SAFETY.md)): another process,
or `std::fs` calls in the same process, modifying or truncating a mapped
file; `unsafe` functions used against their documented contract;
`SIGBUS` from a device read error on a mapped page.

## Supported versions

| Version | Fixes |
|---------|-------|
| latest 1.x minor | yes |
| older 1.x | no: upgrade, 1.x releases are semver-compatible |
| 0.9.x and earlier | no: upgrade to 1.x, which fixes the soundness bugs found in 0.9 |

Fixes are released as a patch or minor version and listed under
"Security" in [CHANGELOG.md](CHANGELOG.md).
