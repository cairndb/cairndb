---
title: Conflicts
---

# Conflicts

A **conflict** is how CairnDB tells your app that two devices changed the same field to different values at the same time, and that the field's merge rule (`keepBoth`, the default) wants a person or your code to choose. Nothing is lost: both values are kept until your app resolves the conflict.

Conflicts appear when devices merge their changes. Sync between devices is **planned** (see the [roadmap](https://github.com/cairndb/cairndb/blob/main/ROADMAP.md)), so in the alpha you meet conflicts in tests, where [`cairndb/testing`](testing.md) connects two databases in one process. The examples on this page do that: `laptop` and `phone` stand for two devices.

## See two devices merge

```ts file=samples/run/conflicts.ts region=setup
```

```ts file=samples/run/conflicts.ts region=edit-apart
```

Each field followed its merge rule:

- `stock` is a counter: both sales count.
- `price` is `lastWins`: the later change wins, with no conflict.
- `name` is `keepBoth`: the record is **in conflict**. Meanwhile the field shows a **provisional value**: the later of the two, the same on every device.

"Later" is decided by each change's clock reading (its time in milliseconds, then a counter for changes made in the same millisecond), then by device id, so every device picks the same one.

## Read a conflict

```ts file=samples/run/conflicts.ts region=read-conflict
```

`record.conflicts` holds each field in conflict, by field path:

| Name | What it holds |
|---|---|
| `base` | The value before the competing changes; `undefined` if there was none. |
| `versions` | Each competing value with its `device`, `time` and `author`, oldest first, by the rule for "later" above. |
| `provisional` | The value the field shows meanwhile: the last version's. |

## Find records in conflict

```ts file=samples/run/conflicts.ts region=find-conflicts
```

Queries match and sort a field in conflict by its provisional value.

## Resolve a conflict

```ts file=samples/run/conflicts.ts region=resolve
```

`resolve(field, value)` writes the value to keep: one of the versions, or a new one. The conflict closes on every device that receives the resolution. Any ordinary update of the field closes it too; `resolve` also checks that the conflict is still open, and fails with [`noConflict`](../generated/errors.md#no-conflict) if another device resolved it first.

If a change arrives that the resolution had not seen, the conflict opens again, with the resolution as one of the versions.

## Deleted on one device, changed on another

```ts file=samples/run/conflicts.ts region=delete-conflict
```

When one device deletes a record and another changes it at the same time, the collection's `onDelete` setting decides:

| `onDelete` | Result |
|---|---|
| `keepBoth` (default) | The record stays, with a **delete conflict** (`record.deleteConflict`): who deleted it, from which device, when. `resolveDelete(true)` keeps it; `resolveDelete(false)` deletes it. |
| `editWins` | The record stays. No conflict. |
| `deleteWins` | The record stays deleted. The changes stay in its history. |

## Write your own merge rule

```ts file=samples/run/custom-rules.ts region=custom
```

A **custom rule** is a function your app registers by name and names in the schema as `custom:<name>`. When a field has competing values, it gets one object with the `collection` and `field` names, the `base` and the `versions` (each with `value`, `device` and `time`, oldest first, as on a conflict) and returns the value to show. There is never a conflict.

The function must give the **same result on every device**: it may not read the clock, random numbers or anything outside its input. Its result is worked out when the record is read; it is never stored. If it throws or returns a value of the wrong type, the field keeps both values, as with `keepBoth`, and the database sends a `ruleFailure` [event](events-and-logs.md).

In Node, give `rules` as an object of functions. In browsers, the database runs in a Worker, so give the URL of a module that exports `rules`: see [Web](../platforms/web.md#custom-rules-and-migrations).

## Limits

- Concurrent inserts of the same key do not fail: they merge into one record, field by field. Let CairnDB make keys when records should stay apart.
- A rule cannot keep a value unique across records, or keep a number from going below zero: devices write apart and learn of each other later. See [Is CairnDB right for you?](../getting-started/right-for-you.md).

## Learn more

- [Glossary](../getting-started/glossary.md): the terms these pages use.
- [Concepts](../getting-started/concepts.md#merging): merging in plain words.
- [Merge rules](../generated/spec/merge-rules.md): every rule, exactly.
