# 0010. Migrations translate old writes on read; they never write

- **Status:** accepted
- **Date:** 2026-12-09
- **Decided by:** maintainers

## Context

Apps need to transform data when their schema changes: split a field, turn text into a number, drop records the new version does not keep. Schema changes so far only add, remove and rename fields and change rules, with no change to data ([data-model.md section 9](../spec/data-model.md#9-schema-changes)).

With sync, a transformation must stay correct when:

- devices move to the new version at different times, or at the same time while apart;
- devices still on the old version keep writing, and their writes arrive after others moved up;
- an old-version write and a new-version write change the same data at the same time.

Every device that holds the same writes and runs the same versions must show the same records ([merge-rules.md section 1](../spec/merge-rules.md#1-the-goal)), and nothing written may be lost without notice ([CONTRIBUTING.md section 9](../CONTRIBUTING.md#9-what-we-do-not-do)).

## Decision

1. **A migration translates writes; it never writes.** Each write made under an older schema version is read in the new version's shape. The translation keeps the write's id, clock reading and what it saw; it changes only the write's changes and, for deletes, its kind. Merging then treats translated writes like any others ([spec/migrations.md](../spec/migrations.md)).
2. **A migration is a list of steps per collection and version.** A step reads named fields of the old shape (`from`) and either sets named fields of the new shape or deletes records. A write runs a step if it changes one of the step's inputs or makes the record appear; it also runs the delete step if a migration delete is open on the record before it.
3. **Built-in steps first.** Steps are written in a small expression language with exactly defined results (`copy`, `value`, `split`, `join`, `concat`, `trim`, `lower`, `upper`, `number`, `deleteIf`), so every language gives the same results. Custom functions are allowed, with exact types per binding and a list of forbidden operations, and each declares examples in the schema that every binding checks when the function is registered.
4. **One step on concurrent old writes gives one version.** Current versions of an output that come from one step collapse into one computed version, the step run once on the old state of those writes and what they saw, timed at the latest of them, unless the step's inputs conflict there. The output's merge rule then applies between it and any other version.
5. **Migrations never change which writes close a user's delete.** That is decided by a write's stored kind; migration deletes and keeps otherwise close only migration deletes.
6. **Functions are deterministic and fixed.** Same input, same output, everywhere, for as long as the app lists the version. A function that fails gives no change for that write; the failure is reported, kept, and retried when the app's functions build changes or the app asks. In development mode it stops the move, and the database stays on the version it had. In release builds the move completes.
7. **Translations are derived data**, kept in tables beside the record tables, rebuilt with them and never sent ([storage.md section 13](../spec/storage.md#13-migrated-writes)). A shape is kept once per write, for the last version with steps, holding only the steps' outputs. Moving up is all or nothing and blocks opening; it may translate in batches before the final transaction, and reports progress.

## Consequences

- Concurrent and late writes behave by the existing rules. A late old-version write and a concurrent new-version edit of the same field give a conflict under `keepBoth`; an old resolution resolves the new-shape conflict too. No migration result competes with another device's.
- Two devices that move up apart write nothing, so there is nothing to compare or merge.
- Sync and the log do not change. Devices on old versions never see a translation, and a database that never moves up never pays for one.
- Apps must keep every version's migration functions, unchanged, as long as they list the version. A real change needs a new version.
- A device translates each old write once per later version with steps. Translating a write computes the record's old state from what the write saw, which costs more than a plain merge. Benchmarks should measure it.
- No backward migration: devices on older versions do not see values written in a newer shape.
- Steps cannot read or set counters or sets in phase 1; moving data into them needs ordinary writes.
- A failed function does not stop the move in release builds; its outputs keep older values until it is fixed. Stopping would be safe only if every device failed at the same moment, but a write that makes a function fail can arrive after other devices moved up, and they cannot go back. So the failure is reported and retried, and development mode stops the move so that developers find it before release.
- A user's delete is closed in the new shape exactly when it is closed in the old one, by the writes' stored kinds, so a migration never resolves or reopens it.
- Concurrent old edits of different inputs of one step collapse into one version under every rule, also when a new-version write competes with them, so `lastWins` and custom rules on outputs lose no old edit to a half-right value. Forbidding those rules on outputs of steps with several inputs was the other choice; it was not taken because it would force `keepBoth` conflicts that nobody made.
- Custom functions can still differ between languages beyond what their examples cover; built-in steps cannot.

## Options considered

- **Every device runs the migration and writes the results.** Results from the same input are equal, so concurrent migration writes merge as one. But a migration write sees everything its device holds. When an old-version write arrives late, running the migration again writes over any new-version edit made at the same time, without a conflict; and a conflict between two old writes collapses into one migrated value. Every device also adds a write per record to the log, which format 1 never removes. Rejected: it loses data quietly.
- **One device runs the migration and the others receive the results.** Needs a coordinator, which local-first apps do not have, and leaves devices that move up offline unable to read. Late old-version writes have the same problem as above. Rejected.
- **Compute the new fields from the merged old record on each read** (a whole-record function over the current state). Simple, but new-version edits to the same fields then have no place in the order: either they hide the migration's value forever, or the migration's value hides them. Translating each write keeps that order. Rejected.
- **A whole-record function instead of steps with inputs and outputs.** Without knowing which fields a function reads, a translated write would have to set every output, so any old write would conflict with any new edit of any output, and a resolution of an old conflict could not be told apart from an unrelated edit. Rejected; steps cost the app one line each.
