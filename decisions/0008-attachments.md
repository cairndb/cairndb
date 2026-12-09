# 0008. Attachments: files belong to records, in an optional add-on

- **Status:** accepted
- **Date:** 2026-12-09
- **Decided by:** maintainers

## Context

Apps need to keep files with their data: photos, receipts, documents. [ADR 0001](0001-scope.md) lists "files" as an optional add-on, and [ADR 0002](0002-repository-layout.md) names a `File` entity. The draft data model gave fields a `fileRef` type, a reference holding a file's id, size, media type and hash.

Three things were open:

- **The name** developers see.
- **Where a file belongs:** in a field of the record, or beside the record.
- **Where the content is kept.** Different apps want file content on the device only, on the relay, or in storage they already run.

## Decision

**1. The name is attachment.** The entity is `Attachment`, the add-on is the attachments add-on (Rust feature `attachments`, JavaScript subpath `cairndb/attachments`), and the commit area is `attachments`. This replaces "files" in [ADR 0001](0001-scope.md) and the `File` entity in [ADR 0002](0002-repository-layout.md).

**2. An attachment belongs to a record, not to a field.**

- A record has zero or more attachments, each with an id unique in the record, a media type, a size and a content hash.
- The app adds, reads and removes them through the record (for example `record.putAttachment(...)`, `record.getAttachment(id)`).
- There is no field type for files. `fileRef` is removed from the data model and the query format.
- A collection turns attachments on in its schema. Without the add-on, a schema that turns them on is refused.

**3. Attachments are an optional add-on, and where the content is kept is pluggable.** The add-on defines an interface for an attachment store; CairnDB ships stores for the device and for the relay, and an app can provide its own.

**4. Left to phase 2,** with sync and encryption: how attachment changes merge, how content is encrypted, chunked, synced and downloaded, size limits, and the store interface itself.

## Consequences

- The core data model and query format no longer deal with files, so phase 1 has nothing to build for attachments.
- Apps that do not use attachments do not carry their code.
- Attachments are not queried by field. Whether a record has attachments, or which, may be added to queries later.
- Merging attachments needs its own rules in the spec, because they are not fields with a merge rule.

## Options considered

- **A `fileRef` field type.** Files could be queried and merged like other fields, but every app pays for it in the core, and a record with many files needs a field per file or an array of references.
- **The name "file".** Plain, but collides with files on disk in documentation and APIs. "Attachment" says that it belongs to a record.
- **One fixed store** (the relay only). Simpler, but apps that must keep files in their own storage could not use the add-on.
