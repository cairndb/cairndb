---
title: Releases
description: The state of CairnDB, what changes between versions, and how to get one.
---

# Releases

CairnDB is in **alpha**. The first alpha, `0.1.0-alpha.1`, not yet published, is the local database for JavaScript and TypeScript, with React hooks, encryption at rest, attachments, and sync between the devices of one person through a relay you run. The encryption has not been reviewed by an outside security expert: see [Security](security.md).

**Expect breaking changes between alphas**, also in how data is stored and synced. A newer version is meant to upgrade the databases of an older one, but an upgraded database no longer opens in the older version, and devices on different versions may not be able to sync. Keep an [export](core/export-import.md) of records you need, and give every device of a database the same version.

All crates and packages share one version number, and versions follow [Semantic Versioning](https://semver.org/). The `cairndb` package exports its version as `VERSION`, a string such as `"0.1.0-alpha.1"`.

- **What changed:** the [changelog](https://github.com/cairndb/cairndb/blob/main/CHANGELOG.md) lists every notable change, with notes for each release.
- **What comes next:** the [roadmap](https://github.com/cairndb/cairndb/blob/main/ROADMAP.md) lists the phases: the rest of sync and encryption, direct sync, collaboration, then mobile and 1.0.
- **Security fixes:** before 1.0, only the latest release gets them. See [Security](security.md).

Once it is published on npm (it is not yet), install the alpha with:

```sh
npm install cairndb@alpha
```
