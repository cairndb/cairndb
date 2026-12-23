# Migrations

- **Status:** draft (phase 1)
- **Covers:** how an app transforms records when its schema changes: declaring a migration, what it does to each write, when it runs, failures, and devices on different versions.
- **Related:** [data-model.md section 9](data-model.md#9-schema-changes) (schema changes), [merge-rules.md](merge-rules.md), [storage.md](storage.md), [ADR 0010](../decisions/0010-migrations-translate-writes.md). Test cases: the `migrate-` files in [`vectors/merge/`](vectors/merge/).

The key words MUST, MUST NOT, SHOULD, SHOULD NOT and MAY are used as described in [RFC 2119](https://www.rfc-editor.org/rfc/rfc2119).

## 1. What a migration is for

Some schema changes need no change to data: adding, removing and renaming fields, or changing a merge rule ([data-model.md section 9.1](data-model.md#91-allowed-changes)). Others do: splitting `name` into `first` and `last`, turning a price written as text into a number, or dropping records the new version no longer wants. A **migration** does these. It belongs to one schema version and one collection, and says how records written under the version before become records of this version.

The hard part is sync. Devices move to a new version at different times, some never do, and writes made under an old version keep arriving after a device has moved up. Every device MUST still show the same records once it holds the same writes and runs the same versions ([merge-rules.md section 1](merge-rules.md#1-the-goal)).

## 2. How a migration works

A migration **never writes**. It changes how a device reads the writes in its log, not the log itself:

- Each write made under an older schema version is **translated**: the device works out what the write means in the new version's shape (section 4). The translated write keeps its write id, its clock reading and what it saw. Only its changes, and sometimes its kind, differ.
- The device then merges the translated writes with the writes made under the new version, by the usual rules ([merge-rules.md](merge-rules.md)).
- The log keeps every write as it was made. Sync sends it unchanged. Devices on older versions never see a translation.

A translated write keeps its place among the other writes. So a write from an old device that arrives late competes, by the usual rules, with the new-version writes made at the same time, and a conflict that existed before the move stays a conflict after it. The translation of a write depends only on the write, on the writes it saw and on the migration functions, so every device computes the same one, whenever it does so. Two devices that move up at the same time write nothing that could compete (section 7.1).

[ADR 0010](../decisions/0010-migrations-translate-writes.md) gives the reasons for this choice over running the migration once and writing the results.

## 3. Declaring a migration

A collection in schema version *k* MAY have a `migrate` list. Each entry is a **step**. A step reads some fields of the record in the shape of version *k* − 1 (its **inputs**, `from`) and either sets fields of version *k* (its **outputs**) or deletes records:

```json
"migrate": [
  { "from": ["name"], "set": {
      "first": { "split": "name", "by": " ", "part": 0 },
      "last":  { "split": "name", "by": " ", "part": 1 } } },
  { "from": ["price"], "to": ["amount"], "run": "parsePrice",
    "examples": [ { "input": { "price": "12,50" }, "output": { "amount": 12.5 } } ] },
  { "from": ["status"], "deleteIf": { "status": "archived" } }
]
```

There are four kinds of step:

| Step | Form | What it does |
|---|---|---|
| built-in value step | `from`, `set` | Sets each field named in `set` to the value of its expression (section 3.3). Its outputs are the keys of `set`. |
| built-in delete step | `from`, `deleteIf` | Deletes the record when every field named in `deleteIf` equals the value given (section 3.3). |
| custom value step | `from`, `to`, `run`, `examples` | Sets the fields in `to` from a function the app registers under the name in `run` (section 3.4). |
| custom delete step | `from`, `delete`, `examples` | Deletes the record when the function the app registers under the name in `delete` returns `true` (section 3.4). |

Apps SHOULD use built-in steps where they can. Their results are defined here exactly, so they are the same in every language. A custom function is the app's code, and each binding runs it in its own language (section 3.4).

### 3.1 The functions

These rules hold for every step, built-in or custom. "The function" is the step's expressions or the app's function.

- The input is the value of each `from` field, as the record shows it in version *k* − 1 after the write being translated (section 4): provisional values for fields in conflict, a custom rule's result, a default for a field with no value written. A field with no value is absent from the input.
- A value step gives a value for each output. An output with no value, or `null`, is unset. A result that names a field that is not an output, or that leaves a `required` output unset, is a failure (section 4.4).
- A delete step gives `true` or `false`.
- The function MUST be deterministic: same input, same output, on every device and platform. It MUST NOT read the time, random numbers, other records, or anything outside its input.
- The function MUST NOT change a result it has given. Translations are computed again whenever a record is computed again ([storage.md section 1](storage.md#1-overview)), so a function that changes would make devices disagree. It MAY start returning a result where it failed before (section 4.4). A real change of behaviour is a new schema version with its own migration.
- The app MUST keep the functions of every version it lists. A write made under version 1 can arrive at any time, and it is translated through every later version (section 4.3).

### 3.2 What is allowed

A version MUST be rejected with `invalidSchema` if, in any collection:

- it is version 1, or the collection is new in this version, and it has a `migrate` list;
- a step does not have exactly one of `set`, `deleteIf`, `run` and `delete`, or has an empty `from`, or a custom step has no `examples` (or, for a value step, no `to`), or a `split` has an empty `by`;
- a `from` path is not a field of the collection in version *k* − 1, or is an `object` field, or a field whose rule is `counter`, `set` or `text`. A counter's or set's value comes from additions on several devices, so a step that read it would turn concurrent additions into competing values. The primary key MAY be read;
- an output is not a field of the collection in version *k*, or is the primary key, an `object` field, or a field whose rule is `counter`, `set` or `text`;
- an expression or a `deleteIf` reads a field that is not in the step's `from`;
- a field is an output of two steps, or there are two delete steps;
- a custom step names a function the app has not registered. Opening fails.

The `migrate` list is part of the schema version, and so of its hash ([storage.md section 4.3](storage.md#43-schema-versions-and-ids)): two devices whose version *k* has different steps run different schemas. The hash covers a custom function's name and examples, not its code. Nothing else detects code that changed under the same name; keeping it unchanged is the app's duty.

A step's output MAY be a field that version *k* − 1 also has, such as a step that trims spaces from `name` into `name`.

### 3.3 Built-in steps

An expression gives one output's value from the step's input. Strings are handled as sequences of Unicode code points. Every expression except `value` and `concat` gives no value when the field it reads has none. An expression applied to a value of the wrong type fails (section 4.4), and so does a result that does not fit the output's type ([data-model.md section 6.2](data-model.md#62-types)). One conversion is made: an `integer` or `date` value fits a `number` output exactly when a 64-bit float holds it exactly; otherwise it fails.

| Expression | Value |
|---|---|
| `{"copy": "f"}` | The value of `f`. |
| `{"value": v}` | `v`, written as a default of the output's type is written in a schema. |
| `{"split": "f", "by": "s", "part": 0}` | The string `f` cut at the first place where `s` occurs (`s` is not empty): part 0 is the text before it, part 1 the text after it. If `s` does not occur, part 0 is the whole string and part 1 has no value. |
| `{"join": ["f", "g"], "by": "s"}` | The strings among `f`, `g`, … that have a value, in order, with `s` between each two. No value if none has one. |
| `{"concat": [e1, e2]}` | The strings given by the expressions `e1`, `e2`, …, one after another; an expression with no value counts as the empty string. Each MUST give a string: inside `concat`, `{"value": v}` takes `v` as a string, and any other value (`null` included) fails. |
| `{"trim": "f"}` | The string `f` without the code points U+0009, U+000A, U+000B, U+000C, U+000D and U+0020 at its start and end. No others are removed. |
| `{"lower": "f"}`, `{"upper": "f"}` | The string `f` with the letters `A` to `Z` changed to `a` to `z`, or the other way. No other code point changes. |
| `{"number": "f"}` | The string `f` read as a number. For an `integer` or `date` output it MUST match `-?[0-9]+` and fit 64 bits. For a `number` output it MUST match `-?[0-9]+(\.[0-9]+)?`, and the result is the 64-bit float nearest to it (ties to even); a number beyond the largest finite 64-bit float fails. Otherwise the expression fails. |

A built-in delete step `{"deleteIf": {"f": v, …}}` gives `true` when every field named equals its value, compared as in [merge-rules.md section 10](merge-rules.md#10-equal-values), with `null` for a field with no value.

### 3.4 Custom functions

A binding passes a custom function its input as an object keyed by field path, with each value in an exact form:

| Type | Passed as |
|---|---|
| `string` | the language's string. The function MUST treat it as code points: no indexing or lengths in UTF-16 or UTF-8 units. |
| `integer`, `date` | an exact 64-bit integer: `bigint` in JavaScript, `Int64` in Swift, `Long` in Kotlin. Never a floating-point number. |
| `number` | a 64-bit float. |
| `boolean`, `bytes`, `array` | the language's boolean, byte array and list. |

Results are read back the same way. A custom function MUST NOT use, because their results differ between languages, platforms or versions:

- locale-dependent operations: case mapping beyond the letters `A` to `Z`, collation, number and date formatting;
- Unicode normalisation and Unicode character classes;
- floating-point maths other than `+`, `−`, `×`, `÷` and square root, which IEEE 754 defines exactly; trigonometric, exponential and logarithmic functions and `pow` are not allowed;
- turning floats into text, or text into floats, other than as `number` does (section 3.3);
- the iteration order of hash maps or sets.

**Examples.** A custom step MUST declare `examples`: one or more pairs of an `input` and the `output` the function must give for it (an object of output values, or `true` or `false`). They are written in the typed canonical form of defaults ([storage.md section 4.3](storage.md#43-schema-versions-and-ids)) and are part of the schema hash. When the app registers the function, the binding MUST run every example. If one gives another result, or fails, the step counts as failing for every write (section 4.4), and the `migrationFailed` event says that the examples do not match. Apps SHOULD put the inputs where languages differ most into their examples: text with characters outside ASCII, large integers, fractions.

## 4. Translating a write

Each write has a **shape at version *j*** for every version *j*. At the version it was made under, and at older versions, its shape is the write as stored, with only the changes to fields that version knows. At a newer version *k*, its shape is its shape at version *k* − 1, translated by version *k*'s steps for its collection, as follows. When version *k* has no steps for the collection, the translation only drops changes to fields that version *k* no longer has.

Some terms, for a write *w* of one record:

- **Past:** the record's writes that *w* saw ([merge-rules.md section 4](merge-rules.md#4-what-at-the-same-time-means)).
- **Old state after *w*:** the record as a device on version *k* − 1 shows it from the past and *w*, each in its shape at version *k* − 1. **Old state before *w*:** the same from the past alone.
- **New state before *w*:** the record as a device on version *k* shows it from the past, each write in its shape at version *k*.

The shape of *w* at version *k* is:

1. **Kept changes.** *w*'s changes, in its shape at version *k* − 1, to fields that version *k* still has, by field id ([data-model.md section 6.1](data-model.md#61-declaring-a-field)). Each keeps the merge rule it records and the version it counts as made under. Changes to fields that version *k* removed drop out of the shape; they stay in the log.
2. **Not translated.** If *w* is a delete in its shape at version *k* − 1 (a delete, or a write a migration made a delete, section 4.2), or the old state after *w* shows no record (for example, the record is deleted under `deleteWins`), the shape is the kept changes, with the kind of *w*'s shape at version *k* − 1. No step runs.
3. **Value steps.** Each value step that *w* runs (section 4.1) and that does not fail (section 4.4) calls its function on the old state after *w*. For each output, the shape gets a change that sets the field to the result: op 1, the merge rule that version *k* gives the field, counted as made under version *k* wherever a version matters ([data-model.md section 9.2](data-model.md#92-changing-a-merge-rule), and the default of a base, [storage.md section 8](storage.md#8-conflicts-and-counter-totals)). It replaces a kept change to that field.
4. **The delete step** may change the kind (section 4.2).

A translated write keeps everything else: its write id, its clock reading, what it saw, the schema version and `onDelete` it records. Merging, conflicts, bases, the delete rule and history then treat it as any other write ([storage.md section 9.3](storage.md#93-computing-a-record-from-the-log)).

### 4.1 Which steps a write runs

A write runs a step if:

- its shape at version *k* − 1 has a change to one of the step's `from` fields; or
- the old state before it shows no record and the old state after it does: an insert, or a write that brings back a deleted record.

So an insert runs every step, and a later write runs only the steps whose inputs it changed. Two writes that change unrelated fields do not compete in the new shape either: a late old write to `price` does not compete with a new write to `last` (vector `migrate-005`).

Every output of a step a write runs gets a change, even if its value is the same as before. This makes a write that resolves a conflict in the old shape also resolve the conflict it gives in the new shape (vector `migrate-012`). Concurrent old writes that change different inputs of one step do not compete either: section 4.5.

### 4.2 Deleting records

A write also runs the delete step if the migration has deleted the record before it: the old state before it shows the record, and the new state before it has an open migration delete (below).

When a write runs the delete step, and the function returns:

- `true`: the write becomes a **migration delete**: a delete, not an edit ([merge-rules.md section 8.1](merge-rules.md#81-several-deletes-and-what-counts-as-an-edit)). An insert that becomes one still starts a new life of the record ([merge-rules.md section 9](merge-rules.md#9-inserts)).
- `false`, and the migration had deleted the record before the write: the write becomes a **migration keep**, like `resolveDelete(true)` but narrower. It is an edit. If no delete stays open, the record shows again.
- `false` otherwise: the kind does not change.

**Migrations never change which writes close a user's delete.** A migration delete or keep closes the migration deletes it saw. Whether a write closes a delete made by a user is decided by the write's kind **as stored**, never by its translation: an insert, a delete or a keep (`resolveDelete(true)`) closes a user's delete it saw, as without migrations, even if a migration turned it into a migration delete; an insert that a migration made a migration delete also starts a new life, as any insert does. Other writes never close a user's delete, even if a migration made them a keep. So an old device that archives a record and then makes it active again leaves a user's delete conflict open (vectors `migrate-015` and `migrate-017`), and an old `resolveDelete(true)` closes it in the new shape as in the old (vector `migrate-021`).
A migration delete or keep keeps its changes. They count as versions of their fields, like any write's changes, once the record shows again. Because a migration delete is a delete, the existing delete rules apply to it: a new-version edit made at the same time as an old write that archives the record gives a delete conflict under `keepBoth` (vector `migrate-010`), and keeps the record under `editWins` (vector `migrate-016`).

A write that the delete step does not run for, on a record the migration has not deleted, keeps its kind. So a record that a device on version *k* writes is not deleted by the delete step, unless a write from an older version later changes the step's inputs.

### 4.3 Several versions

A write made under version 1 on a device that runs version 3 is translated twice: by version 2's steps, then by version 3's steps applied to its shape at version 2. The state each step reads is computed from shapes at the version before it. A device that moves from version 1 to version 3 gets the same result as one that moved to version 2 first (vector `migrate-007`).

### 4.4 When a function fails

A function **fails** if it throws, returns a value that does not fit its field ([data-model.md section 6.2](data-model.md#62-types)), breaks a rule of section 3.1, or belongs to a custom step whose examples do not match (section 3.4). A step, built-in or custom, also fails, and is not run, if a value it reads does not fit its field. No device takes such a value in ([storage.md section 5.5](storage.md#55-taking-in-a-transaction-from-another-device), check 3), but a log can hold one from before a device made that check. The failure is the step's alone: it MUST NOT fail the call that took the write in, or the move. In the same way, a custom merge rule given such a value fails ([merge-rules.md section 5.6](merge-rules.md#56-custom)). Then:

- a value step gives no change of its own for that write. Each output keeps the write's own kept change to it, if the write changed that field itself (a step that trims `name` into `name` leaves the write's untrimmed value), and otherwise what the other writes give it, or no value (vectors `migrate-011` and `migrate-024`);
- a delete step counts as returning `false`.

A failed step whose output is `required` leaves it unset, also in an insert's translation. The record shows its other values and is listed as failing; `required` is not enforced on that field of that record until a translation succeeds.

The failure MUST be reported to the app with an event `migrationFailed` that names the schema version, the collection, the record's key and the step (by its place in the list as the app wrote it). The core keeps a list of the failed translations ([storage.md section 13](storage.md#13-migrated-writes)) and tries them again when the functions may have changed: when the app opens the database with another **functions build**, a string the app gives at opening that it changes whenever it changes its custom functions or merge rules, or when the app asks for a retry. A retry computes again every record in the list, and every record with an open conflict whose base could not be worked out again ([storage.md section 13](storage.md#13-migrated-writes)). It translates again the failed translations and every translation that read a state a failed one helped to make (sections 4 and 4.3), and keeps the others: a result can only replace a failure, and it never changes a result that a function returned from a state with no failure in it (section 3.1).

So outside development mode, a version's move completes even when a function fails, and the failed outputs keep older values until the function is fixed. This is deliberate: a write that makes a function fail can arrive after other devices moved up, and those devices cannot go back. Stopping only the devices that hold the write when they move would leave devices disagreeing for good.

**In development mode** (a binding setting, off by default in release builds, as in [query.md section 10.3](query.md#103-queries-with-no-usable-index)), a failure while moving to a version MUST make opening fail with `migrationFailed`, and the database MUST stay on the version it had (section 5.2). This shows the developer the bug before release. A failure after the move, while taking in a write, is reported as above.

The result is the same on every device, because the function is deterministic: every device that holds the write fails on it.

### 4.5 One step on concurrent old writes

A step with several inputs, run on concurrent old writes that changed different inputs, gives competing values that are each half right. For example, with the step `{"from": ["first", "last"], "set": {"full": {"join": ["first", "last"], "by": " "}}}`, one old device changes `first` to `"Augusta"` and another changes `last` to `"King"` at the same time. Translated, they set `full` to `"Augusta Lovelace"` and `"Ada King"`. Under `lastWins` one change would be lost; under `keepBoth` it would be a conflict that nobody made.

So the device first **collapses** an output's current versions ([merge-rules.md section 4](merge-rules.md#4-what-at-the-same-time-means)). Among them, take each **group** of two or more that are that output's changes from the same step (same version, same place in its `migrate` list). A step's place is counted in the **resolved order**: the steps sorted as the schema's resolved form sorts them ([storage.md section 4.3](storage.md#43-schema-versions-and-ids)), not as the list is written. Two lists with the same steps in another order have the same schema hash, so they MUST mean the same places:

1. the device computes the **old state** of the record from the group's writes and every write they saw, each in its shape at the version before the step's;
2. if that state shows the record, has no open conflict on any of the step's inputs, and the step does not fail on it, the group is replaced by one **computed version**. Its value is the step's result on that state. Its write is the latest write of the group in write order ([merge-rules.md section 3.3](merge-rules.md#33-write-order)), which gives its device, time and place in the order. It saw what every write of the group saw. Like a custom rule's result, its value is computed, never stored as a write ([merge-rules.md section 5.6](merge-rules.md#56-custom));
3. otherwise the group stays as it is.

Then the output's merge rule is chosen and its base found from the versions left after this collapse, before equal values count as one; then equal values count as one ([merge-rules.md sections 4 and 10](merge-rules.md#10-equal-values)), and the rule applies to the versions left, as usual. So when only the group competes, the output shows the computed value with no conflict, whatever its rule. When a concurrent new-version write competes too, the rule decides between it and the computed version: under `lastWins` the later of the two wins (vector `migrate-022`); under `keepBoth` the two conflict (vector `migrate-023`). When the inputs really conflict in the old shape, the group stays, and the output conflicts too under `keepBoth` (vector `migrate-019`).

In the example, the old state has `first: "Augusta"` and `last: "King"`, so `full` shows `"Augusta King"` (vector `migrate-018`). The result depends only on writes the device holds, so every device that holds them computes it.

## 5. When translation happens

Translations are derived data, like record tables: a device computes them and keeps them, and never sends them ([storage.md section 13](storage.md#13-migrated-writes)).

### 5.1 Writes that arrive

When a device takes in a transaction ([storage.md section 9.2](storage.md#92-a-transaction-from-another-device)) that holds writes made under a version older than its own, it translates them in the same SQLite transaction, then computes their records. The translation of a write depends only on the write, the writes it saw and the registered functions, and the device holds those writes already ([storage.md section 5.5](storage.md#55-taking-in-a-transaction-from-another-device)). So it changes later only when a function's result changes for it: when a failed translation succeeds (section 4.4), or when a custom merge rule that a step's input uses is registered ([storage.md section 9.3](storage.md#93-computing-a-record-from-the-log)). Then the whole record is computed again, with all its translations.

### 5.2 Moving up

Moving to version *k* ([storage.md section 10](storage.md#10-schema-changes)) translates every write the device holds that was made under an older version, in each collection that has steps in version *k* or in an earlier version above the write's, and computes those records again.

- **All or nothing.** The device stays on version *k* − 1 until the move is complete. If the app or the device stops during the move, the database is still on version *k* − 1 the next time it opens, and nothing of the move shows.
- **In batches.** The core MAY translate in batches, each in its own SQLite transaction, before the last transaction that moves the version ([storage.md section 10](storage.md#10-schema-changes)). Such translations are **pending**: kept for version *k*, not read until the move completes. After a crash, the core keeps the pending translations only if the version, its chained schema hash and the functions build (section 4.4) are the ones it recorded when it started; otherwise it removes them and starts again. Pending failures are kept and removed with them. An error during a move that is not a crash, such as a busy database or a full disk, is the same: the finished batches stay pending and the move can be tried again. Only `migrationFailed` in development mode (section 4.4) removes them: the developer fixes the function, and the move starts again from the beginning. A translation never changes once its write's past is held, so pending translations stay right even if the old version wrote more in between: the last transaction only translates the writes that have none yet.
- **Progress.** While moving up, the core MUST report `migrationProgress` events to the app: the schema version, the number of writes translated so far and the number to translate.

### 5.3 What the app sees meanwhile

Moving up happens while the database opens ([storage.md section 4.4](storage.md#44-opening-a-database)), and opening blocks until it completes: the app cannot read or write, and the device does not sync. CairnDB reports progress with the `migrationProgress` events; what to show meanwhile, if anything, is the app's choice.

### 5.4 Cost

For a record with *n* writes made under older versions, a version with steps translates each of them once. A translation needs the old state after the write, and for the delete step the old and new states before it. Implementations SHOULD translate a record's writes in an order where each comes after the writes it saw (the order they were taken in, not write order, [storage.md section 5.5](storage.md#55-taking-in-a-transaction-from-another-device)), and SHOULD reuse states, keyed by the set of writes they cover (a version vector). Computed on its own, each state is a merge of at most *n* writes, so a record would cost about 3*n* merges of *n* writes per version with steps, and a long record could keep the database busy for minutes. Implementations SHOULD instead get a state from one they have by adding the writes it lacks (one whose writes are all among those wanted, compared exactly): a write other than an insert only replaces the versions it saw and closes the deletes it saw. The state after the same device's write before is a good one to start from, since a device's writes mostly see a few writes more each time; the writes it lacks are added in an order where each comes after those it saw. Then a record costs work in proportion to *n* and its number of devices, however many devices' runs of updates it has side by side and in whatever order they arrive, up to the number of states kept. An insert made at the same time as other writes, and a write that goes on from a state no longer kept, MAY still merge all the writes they saw. A state names a write number for each device, so with thousands of devices in one record's writes, each state costs work and memory in proportion to them. A write that arrives later costs at most three merges, but with several versions with steps, the shapes at the versions below the last are worked out again from the log, once per transaction taken in or once per group of them ([storage.md section 9.2](storage.md#92-a-transaction-from-another-device)). A version without steps for a collection costs nothing for it. Storage is one row per translated write plus one row per output it sets; a long output that a later write replaced is stored as a hash and worked out again when it is read, since a step can give each of many small writes a value as long as the whole record ([storage.md section 13](storage.md#13-migrated-writes)).

## 6. History

History reads ([data-model.md section 8](data-model.md#8-history)) show each write in its shape at the device's version. A translated write shows its new-shape changes. A migration delete shows as `delete`, an insert that became one included, and a migration keep as `keep`; both show the changes they carry. A long output that a later write replaced is worked out again for the read ([storage.md section 13](storage.md#13-migrated-writes)); if that does not give the same value, because a function or merge rule fails now, is not registered or gives another result, the write shows its own change to that field, if it has one. Devices on the same version show the same history for the same writes.

## 7. Cases

The examples use version 1 with a field `name`, and version 2 with fields `first` and `last` and the first step of section 3, which splits the name at the first space.

### 7.1 Two devices move up at the same time

Devices A and B hold the record `{ name: "Ada Lovelace" }` and both move to version 2 while apart. Each translates the same insert, with the same past, into `first: "Ada", last: "Lovelace"`. Neither writes anything. When they sync, there is nothing new to exchange from the move, and they show the same record (vector `migrate-002`).

### 7.2 A late write from an older version

Device A moves to version 2. Device C, still on version 1, changes `name` to `"Ada King"`. When A takes in C's write, it translates it: the write changed `name`, so it runs the step and sets `first: "Ada", last: "King"` (vector `migrate-003`). An insert made on C after A moved up is translated in the same way (vector `migrate-014`).

If A had changed `last` to `"Byron"` while C made its change, the two writes did not see each other. In version 2's shape they are concurrent writes to `last`, so under `keepBoth` the field has a conflict: base `"Lovelace"`, versions `"Byron"` (A) and `"King"` (C) (vector `migrate-004`). Nothing is lost.

When C later moves up, it translates its own write in the same way, and shows what A shows.

An old write that saw a new-version write replaces it where its step's outputs overlap, without a conflict, even though the old device could not show that value. If C had received A's `last: "Byron"` before changing `name`, C's change sets `last: "King"` and wins: it is the later write and it saw A's. This is the same as any write replacing a value it saw. The replaced value stays in history.

### 7.3 Devices on older versions

A device on version 1 never sees a translation, because none is sent. It sees writes made under version 2 as writes to fields it does not know: it keeps them, passes them on and does not show them ([data-model.md section 9.4](data-model.md#94-devices-on-different-versions)). So it still shows `name: "Ada Lovelace"` after A writes `first: "Augusta"`, and shows `first: "Augusta"` once it moves up (vector `migrate-006`).

A migration does not run backwards: a value that version 2 writes to a field version 1 does not have does not change what version 1 shows. A field that both versions have, such as a step's output that was also a field in version 1, is shared as usual: version 1 shows the value written to it.

## 8. Limits

- **Plain fields only.** A step cannot read or set a counter or a set field. Turning a number into a counter or a list into a set needs ordinary writes by the app.
- **Old writes replace values they could not show** (section 7.2).
- **Failed outputs stay as they were** until the function is fixed, outside development mode (section 4.4).
- **No backward migration.** Devices on an older version do not see values written in a newer version's shape (section 7.3).
- **Coarse inputs.** A write that changes any input of a step sets all of the step's outputs, so it can compete with a new-version edit of an output whose own inputs it did not change. Steps with fewer inputs and outputs give fewer conflicts.
- **Cost** (section 5.4).

## 9. Checklist for implementations

- A migration writes nothing to the log; translations are derived data, the same on every device that holds the same writes, versions and functions (section 2).
- A write keeps its write id, clock and what it saw; only its changes and kind are translated (section 4).
- Kept changes keep their rule and version; outputs get version *k*'s rule and count as made under version *k* (section 4).
- Built-in expressions give exactly the results of section 3.3; custom functions get exact types, avoid the forbidden operations, and are checked against their examples on registration (section 3.4).
- A step runs for writes that change its inputs, and for writes that make the record show (section 4.1); the delete step also for writes on a record it deleted (section 4.2). Whether a write closes a user's delete depends on its stored kind, never its translation (section 4.2).
- Current versions of an output from one step collapse into one computed version before the merge rule applies, unless the step's inputs conflict in their old state (section 4.5).
- Translation runs through every version in turn (section 4.3).
- A failed step gives no change, or `false`; it is reported, kept, and retried when the functions build changes or the app asks; in development mode it fails the move (section 4.4).
- Moving up is all or nothing, blocks opening, MAY run in batches, and reports progress (sections 5.2 and 5.3).
- Every testable rule here has a case among the `migrate-` files in [`vectors/merge/`](vectors/merge/).
