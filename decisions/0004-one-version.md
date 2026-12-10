# 0004. One version number for every crate and package

- **Status:** accepted
- **Date:** 2026-12-09
- **Decided by:** maintainers

## Context

CairnDB ships many packages: the Rust crates, the npm package, the Swift and Kotlin packages, the relay. Separate versions would make users work out which versions go together.

## Decision

- All crates and packages, and the relay, share one version and are released together.
- Versions follow Semantic Versioning. Before 1.0, a minor release may break the API; every break is listed in the changelog. 1.0 ships once the API and wire format are stable.
- The wire format and the on-disk format carry their own version numbers in the spec, so a library update never silently breaks other devices. The spec says which format versions each release reads and writes.
- Before 1.0, only the latest release is supported. After 1.0, the latest minor, and the one before it for 6 months after its successor ships, get security fixes.

## Consequences

- "Use 0.4 of everything" is the whole compatibility story for users.
- A release can carry a version bump for a package that did not change. That is accepted.

## Options considered

- **Independent versions per package.** Precise, but users need a compatibility table. Rejected.

## Amendments

### 2026-12-10: the table of format versions

The table of the storage, export, key-file, sync protocol and suite versions each release writes and reads is in [spec/README.md](../spec/README.md#format-versions-by-release). The rest of this decision stands.
