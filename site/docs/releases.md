---
title: Releases
---

# Releases

CairnDB is in **alpha**. The first alpha, `0.1.0-alpha.1`, not yet published, is the local database for JavaScript and TypeScript, with React hooks, encryption at rest, and sync between the devices of one person through a relay. Expect breaking changes between alphas.

All crates and packages share one version number, and versions follow [Semantic Versioning](https://semver.org/). The `cairndb` package exports its version as `VERSION`, a string such as `"0.1.0-alpha.1"`.

- **What changed:** the [changelog](https://github.com/cairndb/cairndb/blob/main/CHANGELOG.md) lists every notable change, with notes for each release.
- **What comes next:** the [roadmap](https://github.com/cairndb/cairndb/blob/main/ROADMAP.md) lists the phases: sync and encryption, direct sync, collaboration, then mobile and 1.0.
- **Security fixes:** before 1.0, only the latest release gets them. See [Security](security.md).

Once it is published on npm (it is not yet), install the alpha with:

```sh
npm install cairndb@alpha
```
